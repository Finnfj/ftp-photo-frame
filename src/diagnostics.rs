//! What the frame is doing right now, so that a frame which has stopped can say where it stopped.
//!
//! A hang is only mysterious because nothing records what was being attempted when it began. Every
//! long-lived thread stamps what it is about to do here, and the web app serves the result, so
//! diagnosing a stuck frame is loading a page rather than correlating timestamps in a log.
//!
//! The one rule that makes this useful: reading it must never need anything that can itself be
//! stuck. Everything here is a short critical section over values already in memory, so the status
//! still answers while the FTP side is wedged -- which is exactly when it is worth asking.

use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError},
    time::{Duration, Instant},
};

use crate::frame_state::{FrameState, Snapshot as FrameSnapshot};

/// Names of the threads that report here. Constants rather than free strings so that a typo
/// cannot quietly create a second entry for the same thread.
pub const FETCHER: &str = "photo-fetcher";
pub const DISPLAY: &str = "display";
pub const WEB: &str = "web";
pub const MQTT: &str = "mqtt";

/// What one thread is doing, and since when
#[derive(Debug, Clone)]
pub struct Activity {
    pub doing: String,
    pub since: Instant,
}

/// Something that happened once and is worth knowing the age of
#[derive(Debug, Clone)]
pub struct Event {
    pub what: String,
    pub at: Instant,
}

/// What the mirror last reported about itself. Carried here rather than read from the mirror
/// directly because the web app is started before the mirror exists and must not hold it.
#[derive(Clone, Debug, Default)]
pub struct MirrorReport {
    pub held: usize,
    pub rendered: usize,
    pub listed: Option<usize>,
    pub bytes: u64,
    pub quarantined: usize,
    pub last_sync_seconds_ago: Option<u64>,
    pub bulk_guard_tripped: bool,
    pub out_of_space: bool,
}

impl MirrorReport {
    /// What to tell whoever is looking at the frame, or [None] when there is nothing worth saying.
    ///
    /// Deliberately a quantity rather than an alarm. HTTP went the same way: RFC 9111 retired the
    /// `Warning` header, whose warn-code 110 was literally "Response is stale", because it was not
    /// surfaced usefully -- and kept `Age`. For a frame whose album is mirrored, being somewhat
    /// out of date is the normal and perfectly good state, so saying so loudly every time the
    /// server is busy would be crying wolf.
    ///
    /// `since_start` and `threshold` are both monotonic: this cannot use the wall clock, because
    /// the device has no real-time clock and is wrong about the date after every power cut.
    pub fn staleness(&self, since_start: Duration, threshold: Option<Duration>) -> Option<String> {
        let threshold = threshold?;
        match self.last_sync_seconds_ago {
            Some(seconds) => {
                let age = Duration::from_secs(seconds);
                (age >= threshold).then(|| format!("Album last synced {} ago", roughly(age)))
            }
            /* Nothing has reached the server since the frame started. How old the album is cannot
             * be known -- the last sync was before a power cut, and the clock that would date it
             * is not to be trusted. Saying so beats inventing a number. */
            None => (since_start >= threshold).then(|| {
                format!(
                    "Album not synced since the frame started {} ago",
                    roughly(since_start)
                )
            }),
        }
    }
}

/// A length of time in the words a person would use, without the "ago" -- the callers say that,
/// and one of them said it twice until a test pointed it out.
///
/// Hours up to two days, because "26 hours" places it as yesterday morning in a way "a day" does
/// not. Days after that, because by then the hours are noise.
fn roughly(duration: Duration) -> String {
    let hours = duration.as_secs() / 3600;
    match hours {
        0 => "less than an hour".to_string(),
        1 => "an hour".to_string(),
        hours if hours < 48 => format!("{hours} hours"),
        hours => format!("{} days", hours / 24),
    }
}

#[derive(Debug, Default)]
struct State {
    activities: BTreeMap<&'static str, Activity>,
    last_photo_shown: Option<Event>,
    last_photo_fetched: Option<Event>,
    album_photos: Option<usize>,
    waiting_for_a_photo: bool,
    mirror: Option<MirrorReport>,
}

/// Shared by every thread that reports, and by the web app that serves it
#[derive(Debug)]
pub struct Diagnostics {
    started_at: Instant,
    state: Mutex<State>,
    /// Motion, display and pause, read from the frame's own state rather than copied here. It
    /// keeps to the same rule as this module: reading it never waits on anything stuck.
    frame: OnceLock<Arc<FrameState>>,
}

impl Default for Diagnostics {
    fn default() -> Self {
        Self::new()
    }
}

impl Diagnostics {
    pub fn new() -> Self {
        Self {
            started_at: Instant::now(),
            state: Mutex::new(State::default()),
            frame: OnceLock::new(),
        }
    }

    /// Includes the frame's state -- motion, display, pause -- in every snapshot from now on
    pub fn watch_frame(&self, frame_state: Arc<FrameState>) {
        let _ = self.frame.set(frame_state);
    }

    /// Records what `thread` is about to do. Called before the thing, never after: the whole point
    /// is to name the operation that never finished.
    ///
    /// Repeating the same activity leaves its start time alone. Callers stamp from inside loops,
    /// and a timestamp that restarted every iteration would report a thread stuck for hours as
    /// having been busy for a millisecond -- the opposite of what this is for.
    pub fn doing(&self, thread: &'static str, doing: impl Into<String>) {
        let doing = doing.into();
        let mut state = self.lock();
        match state.activities.get_mut(thread) {
            Some(activity) if activity.doing == doing => (),
            Some(activity) => {
                activity.doing = doing;
                activity.since = Instant::now();
            }
            None => {
                state.activities.insert(
                    thread,
                    Activity {
                        doing,
                        since: Instant::now(),
                    },
                );
            }
        }
    }

    pub fn photo_shown(&self, what: impl Into<String>) {
        self.lock().last_photo_shown = Some(Event {
            what: what.into(),
            at: Instant::now(),
        });
    }

    /// A photo that arrived from the server, which doubles as the last proof that the source was
    /// reachable at all
    pub fn photo_fetched(&self, what: impl Into<String>) {
        self.lock().last_photo_fetched = Some(Event {
            what: what.into(),
            at: Instant::now(),
        });
    }

    pub fn album(&self, photos: usize, waiting_for_a_photo: bool) {
        let mut state = self.lock();
        state.album_photos = Some(photos);
        state.waiting_for_a_photo = waiting_for_a_photo;
    }

    /// Records what the local copy of the album looks like, so that a frame showing photos from
    /// disk can say so rather than looking identical to one still talking to its server.
    pub fn mirror(&self, report: MirrorReport) {
        self.lock().mirror = Some(report);
    }

    pub fn snapshot(&self) -> Snapshot {
        let now = Instant::now();
        let state = self.lock();
        Snapshot {
            uptime: now.saturating_duration_since(self.started_at),
            threads: state
                .activities
                .iter()
                .map(|(name, activity)| ThreadStatus {
                    name,
                    doing: activity.doing.clone(),
                    for_: now.saturating_duration_since(activity.since),
                })
                .collect(),
            last_photo_shown: state.last_photo_shown.as_ref().map(|event| event.aged(now)),
            last_photo_fetched: state
                .last_photo_fetched
                .as_ref()
                .map(|event| event.aged(now)),
            album_photos: state.album_photos,
            waiting_for_a_photo: state.waiting_for_a_photo,
            mirror: state.mirror.clone(),
            frame: self.frame.get().map(|frame_state| frame_state.snapshot()),
        }
    }

    /// A panicking reporter must not make the status unreadable: a poisoned lock here would hide
    /// precisely the evidence somebody came looking for
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Event {
    fn aged(&self, now: Instant) -> AgedEvent {
        AgedEvent {
            what: self.what.clone(),
            ago: now.saturating_duration_since(self.at),
        }
    }
}

/// What a thread is doing and for how long. `for_` rather than an absolute time on purpose: the
/// question being asked is "has something been stuck", and an age answers it without arithmetic.
#[derive(Debug, Clone)]
pub struct ThreadStatus {
    pub name: &'static str,
    pub doing: String,
    pub for_: Duration,
}

#[derive(Debug, Clone)]
pub struct AgedEvent {
    pub what: String,
    pub ago: Duration,
}

/// A reading taken at one moment, owned by the caller so that nothing holds the lock while it is
/// being rendered
#[derive(Debug, Clone)]
pub struct Snapshot {
    pub uptime: Duration,
    pub threads: Vec<ThreadStatus>,
    pub last_photo_shown: Option<AgedEvent>,
    pub last_photo_fetched: Option<AgedEvent>,
    pub album_photos: Option<usize>,
    pub waiting_for_a_photo: bool,
    pub mirror: Option<MirrorReport>,
    /// [None] until [Diagnostics::watch_frame] has been called
    pub frame: Option<FrameSnapshot>,
}

#[cfg(test)]
mod tests {
    use super::*;

    /* What the viewer is told about a stale album */

    fn synced(seconds_ago: Option<u64>) -> MirrorReport {
        MirrorReport {
            last_sync_seconds_ago: seconds_ago,
            ..MirrorReport::default()
        }
    }

    const A_DAY: Duration = Duration::from_secs(24 * 60 * 60);

    /// Being a little out of date is the normal state for a frame showing its own copy. Saying so
    /// every time the server is busy would be crying wolf.
    #[test]
    fn a_recently_synced_album_says_nothing() {
        let report = synced(Some(3 * 60 * 60));

        assert_eq!(
            report.staleness(Duration::from_secs(99999), Some(A_DAY)),
            None
        );
    }

    #[test]
    fn an_album_out_of_date_for_a_day_says_how_long() {
        let report = synced(Some(26 * 60 * 60));

        let notice = report
            .staleness(Duration::from_secs(99999), Some(A_DAY))
            .expect("past the threshold, it should say something");

        assert_eq!(notice, "Album last synced 26 hours ago");
    }

    #[test]
    fn a_long_absence_is_counted_in_days() {
        let report = synced(Some(5 * 24 * 60 * 60));

        let notice = report
            .staleness(Duration::from_secs(99999), Some(A_DAY))
            .unwrap();

        assert_eq!(notice, "Album last synced 5 days ago");
    }

    /// Nothing has reached the server since the frame started, so how old the album is cannot be
    /// known: the last sync was before a power cut, and this device's clock is wrong after one.
    #[test]
    fn an_album_never_synced_this_run_says_so_rather_than_inventing_a_number() {
        let report = synced(None);

        let notice = report
            .staleness(Duration::from_secs(30 * 60 * 60), Some(A_DAY))
            .unwrap();

        assert_eq!(
            notice,
            "Album not synced since the frame started 30 hours ago"
        );
    }

    #[test]
    fn a_frame_that_only_just_started_says_nothing_yet() {
        let report = synced(None);

        assert_eq!(report.staleness(Duration::from_secs(60), Some(A_DAY)), None);
    }

    #[test]
    fn the_notice_can_be_switched_off() {
        let report = synced(Some(400 * 24 * 60 * 60));

        assert_eq!(report.staleness(Duration::from_secs(99999), None), None);
    }

    #[test]
    fn a_thread_reports_what_it_is_doing() {
        let diagnostics = Diagnostics::new();

        diagnostics.doing(FETCHER, "downloading /Photos/IMG_0001.jpg");

        let snapshot = diagnostics.snapshot();
        assert_eq!(snapshot.threads.len(), 1);
        assert_eq!(snapshot.threads[0].name, FETCHER);
        assert_eq!(
            snapshot.threads[0].doing,
            "downloading /Photos/IMG_0001.jpg"
        );
    }

    /// The bug being guarded against is a thread appearing twice because its name was typed
    /// differently in two places, which would make the status say two contradictory things
    #[test]
    fn reporting_again_replaces_the_previous_activity() {
        let diagnostics = Diagnostics::new();

        diagnostics.doing(FETCHER, "listing /Photos");
        diagnostics.doing(FETCHER, "downloading /Photos/IMG_0001.jpg");

        let snapshot = diagnostics.snapshot();
        assert_eq!(snapshot.threads.len(), 1, "one thread, one activity");
        assert_eq!(
            snapshot.threads[0].doing,
            "downloading /Photos/IMG_0001.jpg"
        );
    }

    /// Stamping happens inside loops, so this is the difference between a status that says a
    /// thread has been stuck for an hour and one that always says a millisecond
    #[test]
    fn repeating_an_activity_keeps_the_time_it_started() {
        let diagnostics = Diagnostics::new();

        diagnostics.doing(FETCHER, "waiting for the display");
        std::thread::sleep(Duration::from_millis(30));
        diagnostics.doing(FETCHER, "waiting for the display");

        let elapsed = diagnostics.snapshot().threads[0].for_;
        assert!(
            elapsed >= Duration::from_millis(30),
            "the clock restarted, was {elapsed:?}"
        );
    }

    #[test]
    fn a_different_activity_starts_its_own_clock() {
        let diagnostics = Diagnostics::new();

        diagnostics.doing(FETCHER, "waiting for the display");
        std::thread::sleep(Duration::from_millis(30));
        diagnostics.doing(FETCHER, "downloading a photo");

        let elapsed = diagnostics.snapshot().threads[0].for_;
        assert!(
            elapsed < Duration::from_millis(30),
            "a new activity has to start counting again, was {elapsed:?}"
        );
    }

    #[test]
    fn several_threads_are_reported_together() {
        let diagnostics = Diagnostics::new();

        diagnostics.doing(FETCHER, "downloading");
        diagnostics.doing(DISPLAY, "showing IMG_0001.jpg");
        diagnostics.doing(WEB, "idle");

        let names: Vec<_> = diagnostics
            .snapshot()
            .threads
            .iter()
            .map(|thread| thread.name)
            .collect();
        assert_eq!(names, vec![DISPLAY, FETCHER, WEB], "sorted by name");
    }

    #[test]
    fn events_and_the_album_are_reported() {
        let diagnostics = Diagnostics::new();

        diagnostics.photo_fetched("/Photos/IMG_0001.jpg");
        diagnostics.photo_shown("IMG_0001.jpg");
        diagnostics.album(42, false);

        let snapshot = diagnostics.snapshot();
        assert_eq!(
            snapshot.last_photo_fetched.unwrap().what,
            "/Photos/IMG_0001.jpg"
        );
        assert_eq!(snapshot.last_photo_shown.unwrap().what, "IMG_0001.jpg");
        assert_eq!(snapshot.album_photos, Some(42));
        assert!(!snapshot.waiting_for_a_photo);
    }

    #[test]
    fn nothing_reported_yet_is_an_empty_reading_rather_than_an_error() {
        let snapshot = Diagnostics::new().snapshot();

        assert!(snapshot.threads.is_empty());
        assert!(snapshot.last_photo_shown.is_none());
        assert!(snapshot.last_photo_fetched.is_none());
        assert_eq!(snapshot.album_photos, None);
    }

    /// The status is read while other threads are reporting into it, and a reader that could be
    /// blocked by a reporter would be useless exactly when it is needed
    #[test]
    fn the_status_can_be_read_while_threads_are_reporting() {
        use std::sync::Arc;

        let diagnostics = Arc::new(Diagnostics::new());
        let reporter = Arc::clone(&diagnostics);
        let writing = std::thread::spawn(move || {
            for n in 0..500 {
                reporter.doing(FETCHER, format!("downloading {n}"));
            }
        });

        for _ in 0..500 {
            let _ = diagnostics.snapshot();
        }
        writing.join().expect("the reporting thread must not panic");

        assert_eq!(diagnostics.snapshot().threads[0].doing, "downloading 499");
    }

    #[test]
    fn a_poisoned_lock_still_answers() {
        use std::sync::Arc;

        let diagnostics = Arc::new(Diagnostics::new());
        diagnostics.doing(FETCHER, "downloading");
        let poisoner = Arc::clone(&diagnostics);
        let _ = std::thread::spawn(move || {
            let _guard = poisoner.state.lock().unwrap();
            panic!("poisoning the lock on purpose");
        })
        .join();

        let snapshot = diagnostics.snapshot();

        assert_eq!(
            snapshot.threads[0].doing, "downloading",
            "a panic while reporting must not hide the evidence"
        );
    }
}
