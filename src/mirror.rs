//! The album kept on disk, and the only place the slideshow reads photos from.
//!
//! See [ADR 0002](../docs/adr/0002-mirror-the-album-locally.md). The short version: a photo frame
//! whose server is busy has nothing to show, so the album is copied to the device and the display
//! reads the copy. Fetching stops being a step on the way to showing a photo and becomes a
//! background errand that keeps the copy in step with the server.
//!
//! This is deliberately not a fallback. [Mirror] wraps the real backend and *is* the backend as far
//! as everything above it is concerned, so there is no path from the display to the network and
//! therefore no rarely-exercised branch that only runs during an outage. The offline case and the
//! online case are the same case.

use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::Write as _,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, SystemTime},
};

use anyhow::{Context, Result, anyhow};
use bytes::Bytes;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

#[cfg(test)]
use mock_instant::thread_local::{Instant, MockClock};
#[cfg(not(test))]
use std::time::Instant;

use crate::{
    album_changes::AlbumChanges,
    api_client::{ApiClient, LoginError, PhotoFacts, PhotoNotFound, SortBy},
    cli::SourceSize,
    diagnostics::{Diagnostics, MirrorReport},
    metadata::{Location, Metadata},
};

/// Characters that cannot be part of a file name, or that would make the escaping ambiguous. The
/// photo's key is otherwise left alone so that the directory can be read by a human wondering what
/// is in it -- and, more importantly, so that the index can be rebuilt from the file names alone.
const ESCAPED_IN_FILE_NAMES: &percent_encoding::AsciiSet =
    &percent_encoding::CONTROLS.add(b'%').add(b'/');

/// A key longer than this cannot be a file name on some filesystems. Such a photo is simply not
/// mirrored; it is a photo like any other, only unavailable while the server is away.
const LONGEST_FILE_NAME: usize = 200;

/// No wall clock reading before this is believable. The device has no real-time clock, so an
/// unsynchronised one reads as the epoch or as whatever was last saved to disk.
const NOT_BEFORE: &str = "2026-01-01T00:00:00Z";

/// Written by systemd-timesyncd once it has actually heard from a time server. Its presence is the
/// only cheap, local proof that the clock means anything.
const TIMESYNC_MARKER: &str = "/run/systemd/timesync/synchronized";
const TIMESYNC_DIRECTORY: &str = "/run/systemd/timesync";

/// Turns a mirrored original into something the display can decode quickly.
///
/// Decoding is the expensive half of showing a photo on this hardware: a median photo downloads in
/// about 0.9 s and then takes 1.3-2.3 s to decode and scale, with a tail past 100 s that is longer
/// than the interval between photos. Scaling it once, while nobody is waiting, moves that cost out
/// of the display's way for good.
///
/// Deliberately *not* the finished frame. Rotation and the blurred background stay with the
/// display, because baking in a rotation would mean rotating twice when the display applies its
/// own, and because they are cheap once the image is small. What is stored is simply the photo at
/// a size worth decoding.
#[derive(Clone, Copy, Debug)]
pub struct Renderer {
    /// Longest edge of the stored image. Taken from the longest edge of the screen, so that the
    /// result is big enough whichever way the frame is rotated.
    pub longest_edge: u32,
    pub quality: u8,
}

impl Renderer {
    pub fn for_screen((width, height): (u32, u32)) -> Self {
        Self {
            longest_edge: width.max(height),
            quality: 90,
        }
    }

    /// Whether a photo of this size is shown as it is, with no rendering made for it
    fn is_small_enough(&self, (width, height): (u32, u32)) -> bool {
        width.max(height) <= self.longest_edge
    }

    /// Identifies what this renderer produces. Stored beside each render so that a frame moved to
    /// a different screen re-renders rather than serving images cut for the old one.
    ///
    /// The version goes up whenever renderings already on disk are wrong for any screen: v3 is
    /// the first that turns photos the way up their orientation says.
    fn signature(&self) -> String {
        format!("v3-{}-q{}", self.longest_edge, self.quality)
    }

    /// [None] when the photo is already small enough to decode cheaply, in which case there is
    /// nothing to gain: re-encoding it would cost a generation of quality, and on a photo from a
    /// messaging app it produced a file *larger* than the original on the real album. The original
    /// is then shown with its orientation tag intact, which the display's decode honours.
    ///
    /// The rendering holds upright pixels, turned by the decode, and is written with no
    /// orientation tag: carrying the original's over would have it turned twice.
    fn render(&self, original: &[u8]) -> Result<Option<Vec<u8>>> {
        let image = crate::img::load_from_memory(original)?;
        let (width, height) = (image.width(), image.height());
        let longest = width.max(height);
        if self.is_small_enough((width, height)) {
            return Ok(None);
        }
        let scale = f64::from(self.longest_edge) / f64::from(longest);
        let target = |edge: u32| ((f64::from(edge) * scale).round() as u32).max(1);
        let image = crate::img::Framed::resize(&image, target(width), target(height));
        let mut rendered = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut rendered, self.quality)
            /* JPEG has no alpha channel, and a screenshot in the album would otherwise fail here */
            .encode_image(&image.to_rgb8())?;
        Ok(Some(rendered))
    }
}

/// How the mirror decides when to fetch, when to forget and when to stop.
#[derive(Clone, Debug)]
pub struct Policy {
    /// How long between listings of the album
    pub sync_interval: Duration,
    /// How long to wait after a failed listing before the first retry. Doubled after every
    /// further failure, up to `longest_retry`.
    pub first_retry: Duration,
    /// The longest a server that is away goes without being asked again
    pub longest_retry: Duration,
    /// How long one call may spend downloading before it returns and lets the slideshow breathe
    pub budget: Duration,
    /// How long one slice of filling may take while the frame is idle. Shorter than `budget`
    /// because the display can want its photo at any moment, and this is what stands between
    /// asking for one and getting it.
    pub idle_slice: Duration,
    /// Successful listings a photo must be missing from before its copy is removed
    pub missing_listings_before_forgetting: u32,
    /// Days that must also have passed, measured on a clock that is known to be right
    pub missing_days_before_forgetting: i64,
    /// A listing losing more than this fraction of the album at once is not believed
    pub bulk_disappearance: f64,
    /// Consecutive failed passes before a photo is only retried occasionally
    pub failures_before_quarantine: u32,
    /// How long a quarantined photo is left alone, on the monotonic clock: a broken file on the
    /// server is no less broken while the wall clock is untrusted
    pub quarantine_for: Duration,
    /// The share of the free space the mirror may occupy, as a blast radius rather than a budget
    pub free_space_share: f64,
    /// How long the web app has to have left the album alone before a change made through it is
    /// listed. Long enough to cover the gap between one upload of a batch and the next.
    pub quiet_after_change: Duration,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            sync_interval: Duration::from_secs(6 * 60 * 60),
            first_retry: Duration::from_secs(60),
            longest_retry: Duration::from_secs(30 * 60),
            budget: Duration::from_secs(30),
            idle_slice: Duration::from_secs(5),
            missing_listings_before_forgetting: 2,
            missing_days_before_forgetting: 3,
            bulk_disappearance: 0.25,
            failures_before_quarantine: 3,
            quarantine_for: Duration::from_secs(24 * 60 * 60),
            free_space_share: 0.5,
            quiet_after_change: Duration::from_secs(5),
        }
    }
}

/// What the mirror holds about one photo. Everything here can be rebuilt by downloading the photo
/// again, which is what makes losing the index survivable.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
struct Entry {
    /// The backend's change signal as of the last download. Compared only with a later value of
    /// itself.
    fingerprint: Option<String>,
    /// Size of the mirrored file, so the index can report what it occupies without stat-ing
    bytes: u64,
    /// Taken from the backend at download time, so that captions work with the server away
    date: Option<DateTime<Utc>>,
    area: Option<String>,
    country: Option<String>,
    /// Successful listings in a row this photo has not appeared in
    missing_listings: u32,
    /// When it first went missing, on a clock that was trusted at the time
    first_missing: Option<DateTime<Utc>>,
    /// The signature of the display-ready rendering kept for this photo, when there is one.
    /// A different signature means the screen changed and the rendering is cut for the wrong one.
    #[serde(default)]
    render: Option<String>,
}

#[derive(Default, Deserialize, Serialize)]
struct Index {
    entries: BTreeMap<String, Entry>,
    /// Photos that could not be mirrored, kept apart from `entries` because an entry is the
    /// record of a copy and these have none -- or have one that a newer version failed to replace.
    #[serde(default)]
    failures: BTreeMap<String, Failure>,
}

impl Index {
    /// Photos the mirror actually holds.
    ///
    /// Every entry is written for a verified copy, and an empty file is never adopted, so the
    /// filter should never bite. It stays because offering a photo that never arrived is exactly
    /// the fault it would let through, and because indexes written before failures moved out of
    /// `entries` held bytes-less entries for them.
    fn held(&self) -> impl Iterator<Item = (&String, &Entry)> {
        self.entries.iter().filter(|(_, entry)| entry.bytes > 0)
    }

    fn holds(&self, key: &str) -> bool {
        self.entries.get(key).is_some_and(|entry| entry.bytes > 0)
    }

    /// What the mirrored photos occupy on the card
    fn bytes(&self) -> u64 {
        self.entries.values().map(|entry| entry.bytes).sum()
    }
}

/// What the slideshow is handed instead of a backend photo. It carries nothing but the key,
/// because everything else is already on disk.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MirroredPhoto {
    key: String,
}

/// The caption of a mirrored photo, answered from the index rather than the server
struct MirroredMetadata {
    date: DateTime<Utc>,
    area: Option<String>,
    country: Option<String>,
}

impl Metadata for MirroredMetadata {
    fn date(&self) -> DateTime<Utc> {
        self.date
    }

    fn location(&self) -> Location {
        Location::new(self.area.clone(), self.country.clone())
    }
}

/// What the mirror can say about itself, for the status page
#[derive(Clone, Debug, Default)]
pub struct MirrorStatus {
    pub mirrored: usize,
    pub rendered: usize,
    pub listed: Option<usize>,
    pub bytes: u64,
    pub quarantined: usize,
    pub last_sync_seconds_ago: Option<u64>,
    pub bulk_guard_tripped: bool,
    pub out_of_space: bool,
}

/// A photo that could not be mirrored
#[derive(Default, Deserialize, Serialize)]
struct Failure {
    /// Consecutive passes in which it failed
    count: u32,
    /// The listing's facts when it last failed. Different facts mean a different file, which
    /// deserves a fresh start rather than the old one's quarantine.
    fingerprint: Option<String>,
    /// When the quarantine started, on the monotonic clock: a broken file is no less broken while
    /// the wall clock is untrusted. Meaningless across a restart, so not saved; a quarantined photo
    /// starts its wait again when the frame does.
    #[serde(skip)]
    quarantined_at: Option<Instant>,
}

struct State<P> {
    index: Index,
    /// The last successful listing, kept so that filling can continue after the listing that
    /// discovered the work has finished. Behind an [Arc] per photo so that one can be taken out to
    /// download without holding the lock across the transfer, and without asking the backends'
    /// data types to be cloneable.
    listing: Vec<Arc<P>>,
    /// Keys of that listing, in the order the backend returned them
    order: Vec<String>,
    last_listing: Option<Instant>,
    last_sync: Option<Instant>,
    /// How long to leave a server alone that has just failed a listing or a download
    server: Backoff,
    /// Photos that failed since the last listing. Each is tried once per pass: three failures in
    /// a row within one pass say nothing three passes would not, and they hold up every photo
    /// behind it in the listing.
    failed_this_pass: std::collections::BTreeSet<String>,
    bulk_guard_tripped: bool,
    out_of_space: bool,
    /// A change made through the web app has been listed, and the slideshow is yet to hear that
    /// it is mirrored
    change_to_announce: bool,
}

/// Leaves a server alone for a while after it has failed, for longer the more often it fails.
///
/// Politeness towards a server that is already in trouble: the fetcher asks for idle work several
/// times a second, and the NAS this was written for stops answering precisely when somebody else is
/// busy with it.
#[derive(Default)]
struct Backoff {
    /// Failures in a row
    failures: u32,
    last_failure: Option<Instant>,
}

impl Backoff {
    /// Records a failure, and answers how long the server is now left alone
    fn failed(&mut self, policy: &Policy) -> Duration {
        self.failures = self.failures.saturating_add(1);
        self.last_failure = Some(Instant::now());
        self.wait(policy)
    }

    fn resting(&self, policy: &Policy) -> bool {
        self.last_failure
            .is_some_and(|at| Instant::now() - at < self.wait(policy))
    }

    /// Exponential so that an outage of minutes is noticed quickly, capped so that an outage of
    /// days is noticed within the cap.
    fn wait(&self, policy: &Policy) -> Duration {
        let doublings = self.failures.saturating_sub(1).min(16);
        policy
            .first_retry
            .saturating_mul(1 << doublings)
            .min(policy.longest_retry)
    }
}

/// The server failed while the mirror was downloading from it
#[derive(Debug)]
struct ServerTrouble;

impl std::fmt::Display for ServerTrouble {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the server failed the download")
    }
}

/// Keeping a photo would take the mirror past its share of the card
#[derive(Debug)]
struct OutOfRoom;

impl std::fmt::Display for OutOfRoom {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the mirror has no room left for it")
    }
}

impl std::error::Error for OutOfRoom {}

/// A local copy of the album that answers as though it were the backend
pub struct Mirror<A: ApiClient> {
    inner: A,
    photos: PathBuf,
    /// Display-ready copies, derived from `photos` and rebuilt from them whenever they are
    /// missing, stale or unreadable. Never worth a download.
    renders: PathBuf,
    renderer: Option<Renderer>,
    index_file: PathBuf,
    policy: Policy,
    /// The most the mirror may occupy, fixed when it was opened. A blast radius rather than a
    /// budget: at about a gigabyte against nine free it should never be reached.
    cap: Option<u64>,
    /// The wall clock, as far as the mirror is concerned. A function rather than a direct call so
    /// that a test can say what the time is, and can say that nobody knows.
    clock: fn() -> Option<DateTime<Utc>>,
    diagnostics: Option<std::sync::Arc<Diagnostics>>,
    /// Changes made through the web app, which are listed ahead of the schedule. [None] when the
    /// web app is not running, as nothing else changes the album from this side.
    album_changes: Option<AlbumChanges>,
    state: Mutex<State<A::Photo>>,
}

impl<A: ApiClient> Mirror<A> {
    /// Opens, or creates, a mirror in `directory`.
    ///
    /// The index is read if it is there and rebuilt from the directory if it is not, so a lost or
    /// corrupt index costs one round of revalidation rather than the whole copy. Anything an
    /// interrupted pass left behind is swept at the same time, which is what makes the mirror
    /// converge after the power has been cut mid-download.
    pub fn open(inner: A, directory: &Path, policy: Policy) -> Result<Self> {
        let photos = directory.join("photos");
        fs::create_dir_all(&photos)
            .with_context(|| format!("Could not make {}", photos.display()))?;
        let renders = directory.join("renders");
        fs::create_dir_all(&renders)
            .with_context(|| format!("Could not make {}", renders.display()))?;
        sweep_temporary_files(&renders);
        let index_file = directory.join(INDEX_FILE);

        sweep_temporary_files(&photos);
        let index = read_index(&index_file).unwrap_or_else(|error| {
            if index_file.exists() {
                log::warn!("Rebuilding the mirror index: {error:#}");
            } else {
                /* A first run, not a fault. The index is rebuilt from the photos either way. */
                log::debug!("No mirror index yet at {}", index_file.display());
            }
            Index::default()
        });
        let mut index = adopt_unknown_files(index, &photos);
        for failure in index.failures.values_mut() {
            if failure.count >= policy.failures_before_quarantine {
                failure.quarantined_at = Some(Instant::now());
            }
        }
        log::info!(
            "Mirroring the album in {} ({} photos already here)",
            directory.display(),
            index.entries.len()
        );

        let cap = free_space(&photos).map(|free| cap(free, index.bytes(), &policy));
        Ok(Self {
            inner,
            photos,
            renders,
            renderer: None,
            index_file,
            policy,
            cap,
            clock: trusted_now,
            diagnostics: None,
            album_changes: None,
            state: Mutex::new(State {
                index,
                listing: Vec::new(),
                order: Vec::new(),
                last_listing: None,
                last_sync: None,
                server: Backoff::default(),
                failed_this_pass: std::collections::BTreeSet::new(),
                bulk_guard_tripped: false,
                out_of_space: false,
                change_to_announce: false,
            }),
        })
    }

    /// Keeps a display-ready copy of each photo, scaled for this screen.
    pub fn with_renderer(mut self, renderer: Option<Renderer>) -> Self {
        self.renderer = renderer;
        self
    }

    /// Reports what the mirror holds to the status page after every pass.
    pub fn with_diagnostics(mut self, diagnostics: Option<std::sync::Arc<Diagnostics>>) -> Self {
        self.diagnostics = diagnostics;
        self
    }

    /// Lists the album as soon as the web app has changed it, and tells the slideshow once the
    /// change is mirrored. See [AlbumChanges].
    pub fn with_album_changes(mut self, album_changes: Option<AlbumChanges>) -> Self {
        self.album_changes = album_changes;
        self
    }

    /// Replaces the clock, for tests that need a known date or a clock nobody trusts.
    #[cfg(test)]
    fn with_clock(mut self, clock: fn() -> Option<DateTime<Utc>>) -> Self {
        self.clock = clock;
        self
    }

    /// Replaces the free space measured on the card at startup, for tests that need to run out
    /// of it.
    #[cfg(test)]
    fn with_free_space(mut self, bytes: u64) -> Self {
        let held = self.lock().index.bytes();
        self.cap = Some(cap(bytes, held, &self.policy));
        self
    }

    pub fn status(&self) -> MirrorStatus {
        let state = self.lock();
        MirrorStatus {
            mirrored: state.index.held().count(),
            rendered: state
                .index
                .held()
                .filter(|(_, entry)| entry.render.is_some())
                .count(),
            listed: (!state.order.is_empty()).then(|| state.order.len()),
            bytes: state.index.bytes(),
            quarantined: state
                .index
                .failures
                .values()
                .filter(|failure| failure.quarantined_at.is_some())
                .count(),
            last_sync_seconds_ago: state.last_sync.map(|at| (Instant::now() - at).as_secs()),
            bulk_guard_tripped: state.bulk_guard_tripped,
            out_of_space: state.out_of_space,
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State<A::Photo>> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn file_for(&self, key: &str) -> Option<PathBuf> {
        mirrored_photo(&self.photos, key)
    }

    /// Lists the album if a listing is due, then spends up to the budget downloading what is
    /// missing. Every failure here is survivable: the mirror simply stays as it was.
    fn sync(&self, sort_by: SortBy) {
        let _ = self.list_if_due(sort_by);
        let _ = self.fill(self.policy.budget);
        self.report();
    }

    /// Lists the album if a listing is due, and answers whether one succeeded.
    fn list_if_due(&self, sort_by: SortBy) -> bool {
        let changed = self.change_wants_listing();
        if !changed && !self.listing_is_due() {
            return false;
        }
        match self.inner.get_photo_metadata(sort_by) {
            Ok(listing) => {
                self.accept_listing(listing);
                if changed {
                    self.lock().change_to_announce = true;
                }
                true
            }
            /* A failed listing must never be read as an empty album. This is the invariant the
             * whole deletion policy rests on, and it belongs to the backend: it returns an error
             * rather than a short list. Nothing is forgotten on this path. */
            Err(error) => {
                let wait = self.lock().server.failed(&self.policy);
                log::warn!(
                    "Could not list the album, retrying in {} s: {error:#}",
                    wait.as_secs()
                );
                false
            }
        }
    }

    /// Keeps filling while the frame has nothing else to do.
    ///
    /// The fetcher spends most of its life waiting for the display to take a photo -- all night on
    /// a frame with a motion sensor -- and before this that wait was time the mirror could not use.
    /// A frame nobody was watching simply stopped mirroring, which is exactly backwards: those are
    /// the hours when there is nothing to interrupt.
    fn work_while_idle(&self) -> bool {
        let did_something = self.list_if_due(SortBy::TakenTime);
        let filled = self.fill(self.policy.idle_slice);
        self.report();
        did_something || filled
    }

    fn report(&self) {
        let Some(diagnostics) = &self.diagnostics else {
            return;
        };
        let status = self.status();
        diagnostics.mirror(MirrorReport {
            held: status.mirrored,
            rendered: status.rendered,
            listed: status.listed,
            bytes: status.bytes,
            quarantined: status.quarantined,
            last_sync_seconds_ago: status.last_sync_seconds_ago,
            bulk_guard_tripped: status.bulk_guard_tripped,
            out_of_space: status.out_of_space,
        });
    }

    /// Whether the web app has changed the album since the last listing, and has since left it
    /// alone for long enough to list it.
    ///
    /// Overrides both the schedule and a resting server, once: the change was made through that
    /// very server moments ago, which is as good a sign as any that it is answering. Taken whether
    /// or not the listing then succeeds, so a server that does fail it is left alone as usual
    /// rather than asked again on every call.
    fn change_wants_listing(&self) -> bool {
        self.album_changes
            .as_ref()
            .is_some_and(|album_changes| album_changes.take_pass(self.policy.quiet_after_change))
    }

    fn listing_is_due(&self) -> bool {
        let state = self.lock();
        if state.server.resting(&self.policy) {
            return false;
        }
        state
            .last_listing
            .is_none_or(|at| (Instant::now() - at) >= self.policy.sync_interval)
    }

    /// Records a listing, decides what has gone, and keeps it for filling from.
    fn accept_listing(&self, listing: Vec<A::Photo>) {
        let facts: Vec<PhotoFacts> = listing
            .iter()
            .map(|photo| self.inner.photo_facts(photo))
            .collect();
        let listed: std::collections::BTreeSet<&str> =
            facts.iter().map(|fact| fact.key.as_str()).collect();

        let mut state = self.lock();
        let known = state.index.entries.len();
        let missing = state
            .index
            .entries
            .keys()
            .filter(|key| !listed.contains(key.as_str()))
            .count();

        /* A listing that loses a large part of the album at once is not believed. RFC 3659 gives a
         * client no way to tell a complete listing from one truncated while the server is busy, and
         * this mirror is the last copy standing precisely when the server is behaving badly. */
        let bulk = known > 0 && (missing as f64 / known as f64) > self.policy.bulk_disappearance;
        state.bulk_guard_tripped = bulk;
        if bulk {
            log::error!(
                "{missing} of {known} mirrored photos are absent from this listing, which is more \
                 than the mirror will believe at once. Nothing has been removed."
            );
        } else {
            self.forget_what_is_gone(&mut state, &listed);
        }
        /* A photo that has left the album takes its record of failing with it */
        state
            .index
            .failures
            .retain(|key, _| listed.contains(key.as_str()));

        /* Only photos actually on disk have entries: an entry is the record of a copy, not of
         * a sighting. Inventing one here would make the mirror claim a photo it does not have. */
        for fact in &facts {
            if let Some(entry) = state.index.entries.get_mut(&fact.key) {
                entry.missing_listings = 0;
                entry.first_missing = None;
            }
        }
        state.order = facts.into_iter().map(|fact| fact.key).collect();
        state.listing = listing.into_iter().map(Arc::new).collect();
        state.last_listing = Some(Instant::now());
        state.last_sync = Some(Instant::now());
        state.server = Backoff::default();
        state.out_of_space = false;
        state.failed_this_pass.clear();
    }

    /// Removes the copies of photos that have been absent long enough to believe they are gone.
    fn forget_what_is_gone(
        &self,
        state: &mut State<A::Photo>,
        listed: &std::collections::BTreeSet<&str>,
    ) {
        let now = (self.clock)();
        let mut forget = Vec::new();
        for (key, entry) in &mut state.index.entries {
            if listed.contains(key.as_str()) {
                continue;
            }
            entry.missing_listings += 1;
            if entry.first_missing.is_none() {
                entry.first_missing = now;
            }
            /* Nothing is aged out while the clock is untrusted. After a power cut this device's
             * time is restored from a saved stamp and is wrong until a time server answers -- over
             * the network whose absence is the reason this mirror exists. */
            let Some(now) = now else { continue };
            let Some(since) = entry.first_missing else {
                continue;
            };
            if entry.missing_listings >= self.policy.missing_listings_before_forgetting
                && (now - since).num_days() >= self.policy.missing_days_before_forgetting
            {
                forget.push(key.clone());
            }
        }
        for key in forget {
            if let Some(file) = self.file_for(&key) {
                let _ = fs::remove_file(file);
            }
            if let Some(file) = self.render_file_for(&key) {
                let _ = fs::remove_file(file);
            }
            state.index.entries.remove(&key);
            log::info!("{key} has left the album, so its copy has been removed");
        }
    }

    /// Downloads what is missing or stale, for as long as the budget allows.
    fn fill(&self, budget: Duration) -> bool {
        let deadline = Instant::now() + budget;
        /* A frame with nothing mirrored has nothing on screen, so the first photo to land ends
         * the slice and goes to the display. The rest follows while it is being looked at. */
        let cold = self.lock().index.held().next().is_none();
        let mut wrote_anything = false;
        let mut failed_anything = false;
        loop {
            if cold && wrote_anything {
                break;
            }
            if Instant::now() >= deadline {
                break;
            }
            {
                let state = self.lock();
                if state.out_of_space || state.server.resting(&self.policy) {
                    break;
                }
            }
            let Some((photo, fact)) = self.next_to_fetch() else {
                break;
            };
            match self.fetch_and_store(photo.as_ref(), &fact) {
                Ok(()) => wrote_anything = true,
                /* Not the photo's fault, so not counted against it. The pass ends here and the
                 * next listing tries again, in case something has left the album since. */
                Err(error) if error.downcast_ref::<OutOfRoom>().is_some() => {
                    log::error!(
                        "The mirror has reached its share of the free space and has stopped \
                         downloading. Photos already here are unaffected."
                    );
                    self.lock().out_of_space = true;
                }
                /* The server answered the listing and then failed. Every photo left in the pass
                 * would fail the same way, so the pass waits as a failed listing would. It still
                 * counts against the photo, but at most once per pass. */
                Err(error) if error.downcast_ref::<ServerTrouble>().is_some() => {
                    self.record_failure(&fact);
                    failed_anything = true;
                    let wait = self.lock().server.failed(&self.policy);
                    log::warn!(
                        "Could not download {}, leaving the server alone for {} s: {error:#}",
                        fact.key,
                        wait.as_secs()
                    );
                }
                Err(error) => {
                    log::warn!("Could not mirror {}: {error:#}", fact.key);
                    self.record_failure(&fact);
                    failed_anything = true;
                }
            }
        }
        self.announce_a_mirrored_change();
        if wrote_anything {
            /* One directory sync for the whole pass rather than one per photo. Losing a name costs
             * a re-download; losing the bytes behind a name would serve a broken photo for ever,
             * and that is synced separately, per photo, in store(). */
            sync_directory(&self.photos);
        }
        /* Rendering is the other half of the work, and the half that matters most to the display.
         * It costs no network at all, so it carries on when the server is away.
         *
         * Except on a cold start, where the one photo that has landed is wanted on screen now:
         * scaling it first would cost seconds, and the original serves until the next slice. */
        let rendered_anything = !(cold && wrote_anything) && self.render_outstanding(deadline);
        if rendered_anything {
            sync_directory(&self.renders);
        }
        /* Failures are saved too, so that a quarantine outlasts a frame switched off every day */
        if wrote_anything || rendered_anything || failed_anything {
            self.save_index();
        }
        wrote_anything || rendered_anything
    }

    /// Tells the slideshow to rebuild its display sequence once a change made through the web app
    /// has been listed and fetched.
    ///
    /// Not before: a sequence rebuilt while the new photo is still downloading would leave it out,
    /// and wait for the next round after all. A deleted photo needs no download, and is left out
    /// of the very next sequence because that is built from the listing that no longer has it.
    /// Nor is the slideshow kept waiting on a server that has stopped answering mid-pass, or on a
    /// card that is full: what did arrive is worth showing now.
    fn announce_a_mirrored_change(&self) {
        let Some(album_changes) = &self.album_changes else {
            return;
        };
        let stuck = {
            let state = self.lock();
            if !state.change_to_announce {
                return;
            }
            state.out_of_space || state.server.resting(&self.policy)
        };
        if stuck || self.next_to_fetch().is_none() {
            self.lock().change_to_announce = false;
            album_changes.mirrored();
        }
    }

    /// Scales mirrored photos for the screen until the budget runs out.
    ///
    /// Only ever reads what is already on disk: a rendering that is missing, stale or unreadable
    /// is rebuilt from the original, never re-downloaded.
    fn render_outstanding(&self, deadline: Instant) -> bool {
        let Some(renderer) = self.renderer else {
            return false;
        };
        let signature = renderer.signature();
        let mut rendered_anything = false;
        loop {
            if Instant::now() >= deadline {
                break;
            }
            let Some(key) = self.next_to_render(&signature) else {
                break;
            };
            match self.render_one(&key, renderer, &signature) {
                Ok(()) => rendered_anything = true,
                Err(error) => {
                    log::warn!("Could not scale {key} for the screen: {error:#}");
                    /* Remembered as done for this rendering, so that a photo the decoder cannot
                     * read is not re-attempted every single pass. It is still shown: the original
                     * is served instead. */
                    let mut state = self.lock();
                    if let Some(entry) = state.index.entries.get_mut(&key) {
                        entry.render = Some(signature.clone());
                    }
                }
            }
        }
        rendered_anything
    }

    fn next_to_render(&self, signature: &str) -> Option<String> {
        let state = self.lock();
        state
            .index
            .held()
            .find(|(_, entry)| entry.render.as_deref() != Some(signature))
            .map(|(key, _)| key.clone())
    }

    fn render_one(&self, key: &str, renderer: Renderer, signature: &str) -> Result<()> {
        let original = self
            .file_for(key)
            .ok_or_else(|| anyhow!("its name is too long to keep on disk"))?;
        let rendered_file = self
            .render_file_for(key)
            .ok_or_else(|| anyhow!("its name is too long to keep on disk"))?;
        let bytes = fs::read(&original)
            .with_context(|| format!("Could not read {}", original.display()))?;
        match renderer.render(&bytes)? {
            Some(rendered) => {
                store(&rendered_file, &rendered)?;
                log::debug!("Scaled {key} for the screen ({} bytes)", rendered.len());
            }
            None => {
                /* Already small enough. Any rendering left from an earlier screen is now just a
                 * worse copy of the photo, so it goes. */
                let _ = fs::remove_file(&rendered_file);
                log::debug!("{key} is already small enough to show as it is");
            }
        }
        let mut state = self.lock();
        if let Some(entry) = state.index.entries.get_mut(key) {
            entry.render = Some(signature.to_string());
        }
        Ok(())
    }

    fn render_file_for(&self, key: &str) -> Option<PathBuf> {
        let name = percent_encoding::utf8_percent_encode(key, ESCAPED_IN_FILE_NAMES).to_string();
        (name.len() <= LONGEST_FILE_NAME).then(|| self.renders.join(name))
    }

    /// The next photo worth fetching, in listing order, or [None] when the mirror is up to date.
    fn next_to_fetch(&self) -> Option<(Arc<A::Photo>, PhotoFacts)> {
        let state = self.lock();
        for (position, key) in state.order.iter().enumerate() {
            if state.failed_this_pass.contains(key) {
                continue;
            }
            let photo = state.listing.get(position)?;
            let fact = self.inner.photo_facts(photo);
            if let Some(failure) = state.index.failures.get(key)
                && failure.fingerprint == fact.fingerprint
                && let Some(quarantined_at) = failure.quarantined_at
                && Instant::now() - quarantined_at < self.policy.quarantine_for
            {
                continue;
            }
            let entry = state.index.entries.get(key);
            let photo = Arc::clone(photo);
            let have = entry.is_some_and(|entry| entry.bytes > 0);
            let current = entry.is_some_and(|entry| {
                fact.fingerprint.is_none() || entry.fingerprint == fact.fingerprint
            });
            if have && current {
                continue;
            }
            return Some((photo, fact));
        }
        None
    }

    /// Fetches one photo, verifies it, and publishes it only once it is whole.
    fn fetch_and_store(&self, photo: &A::Photo, fact: &PhotoFacts) -> Result<()> {
        let Some(file) = self.file_for(&fact.key) else {
            return Err(anyhow!("its name is too long to keep on disk"));
        };
        let bytes = self
            .inner
            .get_photo_bytes(photo, SourceSize::L)
            .map_err(|error| {
                /* A photo that has gone is the photo's business; anything else is the server's */
                if error.downcast_ref::<PhotoNotFound>().is_some() {
                    error
                } else {
                    error.context(ServerTrouble)
                }
            })?;
        /* Verified here rather than trusted from the wire. A transfer can end early -- this
         * project has a server that answers an abort with two replies and drops the session
         * mid-file -- and a short JPEG that is never decoded would be published as a photo and
         * shown as a torn image. */
        if bytes.is_empty() {
            return Err(anyhow!("the server sent no bytes"));
        }
        image::load_from_memory(&bytes).context("what arrived is not a decodable image")?;
        /* Checked once the size is known for certain, which only the download says */
        if self.would_outgrow(&fact.key, bytes.len() as u64) {
            return Err(OutOfRoom.into());
        }

        let (date, area, country) = match self.inner.get_exif(photo) {
            Ok(metadata) => {
                let location = metadata.location();
                (Some(metadata.date()), location.area, location.country)
            }
            Err(error) => {
                log::debug!("No caption for {}: {error:#}", fact.key);
                (None, None, None)
            }
        };

        store(&file, &bytes)?;

        let mut state = self.lock();
        state.index.entries.insert(
            fact.key.clone(),
            Entry {
                fingerprint: fact.fingerprint.clone(),
                bytes: bytes.len() as u64,
                date,
                area,
                country,
                missing_listings: 0,
                first_missing: None,
                /* These are new bytes, so anything rendered from the old ones is wrong */
                render: None,
            },
        );
        state.index.failures.remove(&fact.key);
        log::debug!("Mirrored {} ({} bytes)", fact.key, bytes.len());
        Ok(())
    }

    fn record_failure(&self, fact: &PhotoFacts) {
        let mut state = self.lock();
        state.failed_this_pass.insert(fact.key.clone());
        let failure = state.index.failures.entry(fact.key.clone()).or_default();
        if failure.fingerprint != fact.fingerprint {
            *failure = Failure {
                fingerprint: fact.fingerprint.clone(),
                ..Failure::default()
            };
        }
        failure.count += 1;
        if failure.count >= self.policy.failures_before_quarantine {
            if failure.quarantined_at.is_none() {
                log::warn!(
                    "{} has failed {} times and will only be retried occasionally",
                    fact.key,
                    failure.count
                );
            }
            /* Restarted on every failure, so a photo that is still broken a day later waits
             * another day rather than being retried every pass from then on */
            failure.quarantined_at = Some(Instant::now());
        }
    }

    /// Whether keeping `incoming` bytes as `key` would take the mirror past its share of the card.
    /// Whatever is already kept as `key` is about to be replaced, so it does not count.
    fn would_outgrow(&self, key: &str, incoming: u64) -> bool {
        let Some(cap) = self.cap else {
            return false;
        };
        let index = &self.lock().index;
        let replaced = index.entries.get(key).map_or(0, |entry| entry.bytes);
        index.bytes() - replaced + incoming > cap
    }

    fn save_index(&self) {
        let state = self.lock();
        match serde_json::to_vec(&state.index) {
            Ok(serialised) => {
                if let Err(error) = store(&self.index_file, &serialised) {
                    log::warn!("Could not write the mirror index: {error:#}");
                } else if let Some(directory) = self.index_file.parent() {
                    sync_directory(directory);
                }
            }
            Err(error) => log::warn!("Could not serialise the mirror index: {error:#}"),
        }
    }
}

impl<A: ApiClient> ApiClient for Mirror<A> {
    type Photo = MirroredPhoto;

    fn is_logged_in(&self) -> bool {
        self.inner.is_logged_in()
    }

    /// A server that will not let us in is fatal only while there is nothing to show. Once the
    /// album is mirrored the frame has a job it can do without the server, and refusing to start
    /// would throw that away.
    fn login(&self) -> Result<(), LoginError> {
        match self.inner.login() {
            Ok(()) => Ok(()),
            Err(error) => {
                if self.lock().index.held().next().is_none() {
                    Err(error)
                } else {
                    log::warn!(
                        "Could not log in to the server, carrying on with the mirrored album: \
                         {error}"
                    );
                    Ok(())
                }
            }
        }
    }

    fn get_photo_metadata(&self, sort_by: SortBy) -> Result<Vec<Self::Photo>> {
        self.sync(sort_by);
        let state = self.lock();
        /* In the order the backend last gave, so that --order by name or time still means what it
         * says, with anything not yet mirrored left out rather than waited for. */
        let mut photos: Vec<MirroredPhoto> = state
            .order
            .iter()
            .filter(|key| state.index.holds(key))
            .map(|key| MirroredPhoto { key: key.clone() })
            .collect();
        if photos.is_empty() {
            /* No listing has succeeded yet this run -- a frame that has just started with the
             * server away. Everything held, in whatever order the index gives. */
            photos = state
                .index
                .held()
                .map(|(key, _)| MirroredPhoto { key: key.clone() })
                .collect();
        }
        Ok(photos)
    }

    fn get_exif(&self, photo: &Self::Photo) -> Result<impl Metadata> {
        let state = self.lock();
        let entry = state
            .index
            .entries
            .get(&photo.key)
            .ok_or_else(|| anyhow!("{} is not mirrored", photo.key))?;
        let date = entry
            .date
            .ok_or_else(|| anyhow!("No date is known for {}", photo.key))?;
        Ok(MirroredMetadata {
            date,
            area: entry.area.clone(),
            country: entry.country.clone(),
        })
    }

    /// Always from disk. There is deliberately no route to the network here.
    ///
    /// The rendering is preferred when there is one, because it is the whole point: the display
    /// decodes a few megapixels instead of twelve. The original is the fallback, so a photo is
    /// still shown while its rendering is outstanding or if it could not be made at all.
    fn get_photo_bytes(&self, photo: &Self::Photo, _: SourceSize) -> Result<Bytes> {
        if let Some(rendered) = self.render_file_for(&photo.key)
            && let Ok(bytes) = fs::read(&rendered)
            && !bytes.is_empty()
        {
            return Ok(Bytes::from(bytes));
        }
        let file = self
            .file_for(&photo.key)
            .ok_or_else(|| anyhow!("{} cannot be kept on disk", photo.key))?;
        match fs::read(&file) {
            Ok(bytes) if !bytes.is_empty() => Ok(Bytes::from(bytes)),
            /* Not mirrored, or mirrored as nothing. Reported the way a photo that has left the
             * album is reported, so the slideshow skips it instead of showing an error. */
            Ok(_) | Err(_) => {
                Err(PhotoNotFound(anyhow!("{} is not mirrored yet", photo.key)).into())
            }
        }
    }

    /// The rendering when there is one. The original only when it is small enough to be shown as
    /// it is, i.e. no rendering is ever coming; a large photo whose rendering is still outstanding
    /// gets [None] rather than its original, which can be many megabytes.
    ///
    /// "Small enough" comes from the original's header, so this costs no decode.
    fn shareable_file(&self, photo: &Self::Photo) -> Option<PathBuf> {
        if let Some(rendered) = self.render_file_for(&photo.key)
            && fs::metadata(&rendered).is_ok_and(|metadata| metadata.len() > 0)
        {
            return Some(rendered);
        }
        let renderer = self.renderer?;
        let original = self.file_for(&photo.key)?;
        let size = image::image_dimensions(&original).ok()?;
        renderer.is_small_enough(size).then_some(original)
    }

    fn work_while_idle(&self) -> bool {
        Mirror::work_while_idle(self)
    }

    fn photo_facts(&self, photo: &Self::Photo) -> PhotoFacts {
        let state = self.lock();
        PhotoFacts {
            key: photo.key.clone(),
            fingerprint: state
                .index
                .entries
                .get(&photo.key)
                .and_then(|entry| entry.fingerprint.clone()),
        }
    }
}

/// The file a mirrored photo lives in. The name is the photo's own path, escaped.
fn mirrored_photo(photos: &Path, key: &str) -> Option<PathBuf> {
    let name = percent_encoding::utf8_percent_encode(key, ESCAPED_IN_FILE_NAMES).to_string();
    (name.len() <= LONGEST_FILE_NAME).then(|| photos.join(name))
}

/// What the mirror's index is kept in, beside the photos and their renderings
const INDEX_FILE: &str = "index.json";

/// A mirrored album as it lies on the card, for anything outside the mirror that would rather read
/// the album from there than from the server.
///
/// The web app is the one such thing: it makes the gallery's previews from these, which is what
/// lets the gallery work while the server is away. It is apart from [Mirror] because the mirror
/// itself is owned by the photo fetcher.
#[derive(Clone, Debug)]
pub struct Album {
    photos: PathBuf,
    renders: PathBuf,
    index: PathBuf,
}

/// The mirror's copy of one photo
#[derive(Clone, Debug)]
pub struct MirroredCopy {
    /// The backend's change signal for the version held, as [PhotoFacts] has it
    pub fingerprint: Option<String>,
    pub photo: PathBuf,
    /// The screen-sized copy, when there is one made from the version held
    pub rendering: Option<PathBuf>,
}

impl Album {
    pub fn in_directory(mirror_directory: &Path) -> Self {
        Self {
            photos: mirror_directory.join("photos"),
            renders: mirror_directory.join("renders"),
            index: mirror_directory.join(INDEX_FILE),
        }
    }

    /// The copy of the photo `key` the mirror holds, or [None] when it holds none.
    ///
    /// Read from the index on the card, which the mirror saves at the end of a pass, after the
    /// photos it describes: it can be behind the files, never ahead of them. A photo replaced in
    /// the pass still under way reads as the version before, and asked for as the new one, does
    /// not match.
    pub fn copy_of(&self, key: &str) -> Option<MirroredCopy> {
        let index = read_index(&self.index).ok()?;
        let entry = index.entries.get(key).filter(|entry| entry.bytes > 0)?;
        Some(MirroredCopy {
            fingerprint: entry.fingerprint.clone(),
            photo: mirrored_photo(&self.photos, key)?,
            rendering: entry
                .render
                .as_ref()
                .and_then(|_| mirrored_photo(&self.renders, key)),
        })
    }
}

/// Builds an album on the card the way a pass leaves one, for tests outside the mirror that read
/// it, without the index's format leaving this module
#[cfg(test)]
impl Album {
    /// Holds each of `photos`, given as its key, its fingerprint and its bytes
    pub fn holding(directory: &Path, photos: &[(&str, Option<&str>, &[u8])]) -> Self {
        let album = Self::in_directory(directory);
        fs::create_dir_all(&album.photos).unwrap();
        fs::create_dir_all(&album.renders).unwrap();
        let mut index = Index::default();
        for (key, fingerprint, bytes) in photos {
            fs::write(mirrored_photo(&album.photos, key).unwrap(), bytes).unwrap();
            index.entries.insert(
                key.to_string(),
                Entry {
                    fingerprint: fingerprint.map(str::to_string),
                    bytes: bytes.len() as u64,
                    ..Entry::default()
                },
            );
        }
        fs::write(&album.index, serde_json::to_vec(&index).unwrap()).unwrap();
        album
    }

    /// With a screen-sized copy of `key`, made from the version held
    pub fn with_rendering(self, key: &str, bytes: &[u8]) -> Self {
        let mut index = read_index(&self.index).unwrap();
        index.entries.get_mut(key).unwrap().render = Some("for this screen".to_string());
        fs::write(mirrored_photo(&self.renders, key).unwrap(), bytes).unwrap();
        fs::write(&self.index, serde_json::to_vec(&index).unwrap()).unwrap();
        self
    }
}

/// Writes `bytes` to `file`, and does not publish the name until the bytes are on the card.
///
/// A rename is atomic against data already written, not against data still in the page cache, so
/// without the flush a power cut can leave the new name in the directory with nothing behind it.
/// This frame is only ever switched off by cutting the power, so that is the ordinary ending.
fn store(file: &Path, bytes: &[u8]) -> Result<()> {
    let temporary = file.with_extension(format!("{}.partial", std::process::id()));
    let written = File::create(&temporary).and_then(|mut handle| {
        handle.write_all(bytes)?;
        handle.sync_all()
    });
    if let Err(error) = written.and_then(|()| fs::rename(&temporary, file)) {
        let _ = fs::remove_file(&temporary);
        return Err(error).with_context(|| format!("Could not write {}", file.display()));
    }
    Ok(())
}

/// Makes the names created in `directory` durable. Called once per pass: losing a name costs a
/// re-download, which is not worth a sync per photo.
fn sync_directory(directory: &Path) {
    match File::open(directory) {
        Ok(handle) => {
            if let Err(error) = handle.sync_all() {
                log::debug!("Could not sync {}: {error}", directory.display());
            }
        }
        Err(error) => log::debug!("Could not open {}: {error}", directory.display()),
    }
}

fn read_index(file: &Path) -> Result<Index> {
    let bytes = fs::read(file).with_context(|| format!("Could not read {}", file.display()))?;
    serde_json::from_slice(&bytes).with_context(|| format!("Could not parse {}", file.display()))
}

/// Deletes what an interrupted pass left behind.
fn sweep_temporary_files(photos: &Path) {
    let Ok(entries) = fs::read_dir(photos) else {
        return;
    };
    for file in entries.flatten() {
        let path = file.path();
        if path.extension().is_some_and(|end| end == "partial") {
            let _ = fs::remove_file(path);
        }
    }
}

/// Takes ownership of any mirrored photo the index does not mention.
///
/// This is what converges the mirror after a power cut: the index is written once per pass, so a
/// cut between a download and the index being saved leaves a perfectly good photo that nothing
/// knows about. Its fingerprint is unknown, so it is revalidated on the next listing rather than
/// trusted.
fn adopt_unknown_files(mut index: Index, photos: &Path) -> Index {
    let Ok(entries) = fs::read_dir(photos) else {
        return index;
    };
    let mut adopted = 0;
    let mut present = std::collections::BTreeSet::new();
    for file in entries.flatten() {
        let path = file.path();
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        let Ok(key) = percent_encoding::percent_decode_str(name).decode_utf8() else {
            continue;
        };
        let key = key.into_owned();
        let bytes = file.metadata().map(|data| data.len()).unwrap_or_default();
        if bytes == 0 {
            let _ = fs::remove_file(&path);
            continue;
        }
        present.insert(key.clone());
        let entry = index.entries.entry(key).or_insert_with(|| {
            adopted += 1;
            Entry::default()
        });
        entry.bytes = bytes;
    }
    /* An index entry with no file behind it is a photo the mirror does not actually have. Dropping
     * it is what makes the next pass fetch it again. */
    index.entries.retain(|key, _| present.contains(key));
    if adopted > 0 {
        log::info!("Adopted {adopted} mirrored photos the index did not mention");
    }
    index
}

/// The wall clock, if there is any reason to believe it.
///
/// The device has no real-time clock. After a power cut the time is restored from a stamp saved
/// periodically to disk, so it is plausible-looking and wrong until a time server is reached. Where
/// systemd-timesyncd is in use its marker file is the proof; otherwise a reading implausibly far in
/// the past is all that can be checked.
fn trusted_now() -> Option<DateTime<Utc>> {
    let now: DateTime<Utc> = SystemTime::now().into();
    if Path::new(TIMESYNC_DIRECTORY).is_dir() && !Path::new(TIMESYNC_MARKER).exists() {
        return None;
    }
    let floor = DateTime::parse_from_rfc3339(NOT_BEFORE).ok()?.to_utc();
    (now >= floor).then_some(now)
}

/// The most the mirror may occupy: its share of the space that is free for it, which includes what
/// it already holds. The free space alone would shrink with every restart as the mirror grows, until
/// a mirror well within its share counted as full.
fn cap(free: u64, held: u64, policy: &Policy) -> u64 {
    ((free + held) as f64 * policy.free_space_share) as u64
}

/// Bytes available on the filesystem holding `path`, where that can be found out.
#[cfg(unix)]
fn free_space(path: &Path) -> Option<u64> {
    use std::os::unix::ffi::OsStrExt;
    let c_path = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut stats: libc::statvfs = unsafe { std::mem::zeroed() };
    (unsafe { libc::statvfs(c_path.as_ptr(), &mut stats) } == 0)
        .then(|| stats.f_bavail as u64 * stats.f_frsize as u64)
}

#[cfg(not(unix))]
fn free_space(_: &Path) -> Option<u64> {
    None
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::Ordering;

    use chrono::TimeZone;

    use super::*;
    use crate::test_helpers::api::{FakeApiClient, FakePhoto, PHOTO};

    /* Two clocks a test can rely on: one that knows the date, and one that admits it does not --
     * which is what this device's clock is after a power cut until a time server answers. */
    fn a_known_monday() -> Option<DateTime<Utc>> {
        Some(Utc.with_ymd_and_hms(2026, 6, 1, 12, 0, 0).unwrap())
    }

    fn a_week_later() -> Option<DateTime<Utc>> {
        Some(Utc.with_ymd_and_hms(2026, 6, 8, 12, 0, 0).unwrap())
    }

    fn nobody_knows() -> Option<DateTime<Utc>> {
        None
    }

    fn temporary_directory(name: &str) -> PathBuf {
        let directory = std::env::temp_dir().join(format!(
            "syno-photo-frame-mirror-{name}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&directory);
        fs::create_dir_all(&directory).expect("a temporary directory has to be creatable");
        directory
    }

    fn open(inner: FakeApiClient, directory: &Path) -> Mirror<FakeApiClient> {
        Mirror::open(inner, directory, Policy::default())
            .expect("a mirror has to open in a fresh directory")
            .with_clock(a_known_monday)
    }

    /// A first pass and then idle work until there is none left, i.e. the whole album mirrored.
    /// A single call no longer does that on a cold mirror, which returns at the first photo.
    fn mirror_everything(mirror: &Mirror<FakeApiClient>) {
        mirror.get_photo_metadata(SortBy::TakenTime).unwrap();
        while mirror.work_while_idle() {}
    }

    fn keys(photos: &[MirroredPhoto]) -> Vec<String> {
        photos.iter().map(|photo| photo.key.clone()).collect()
    }

    /// The whole point: the album is on screen while the server is not answering.
    #[test]
    fn photos_are_served_while_the_backend_is_unreachable() {
        let directory = temporary_directory("unreachable");
        let mirror = open(FakeApiClient::with_album(&["a.jpg", "b.jpg"]), &directory);
        mirror_everything(&mirror);

        /* The server goes away completely */
        mirror.inner.listing_fails.store(true, Ordering::Relaxed);
        MockClock::advance(Duration::from_secs(7 * 60 * 60));
        let photos = mirror
            .get_photo_metadata(SortBy::TakenTime)
            .expect("an unreachable server must not fail the listing");

        assert_eq!(keys(&photos), vec!["a.jpg", "b.jpg"]);
        for photo in &photos {
            let bytes = mirror
                .get_photo_bytes(photo, SourceSize::L)
                .expect("a mirrored photo is readable without the server");
            assert_eq!(bytes.len(), PHOTO.len());
        }
        let _ = fs::remove_dir_all(&directory);
    }

    #[test]
    fn a_mirrored_photo_is_not_downloaded_again() {
        let directory = temporary_directory("no-redownload");
        let mirror = open(FakeApiClient::with_album(&["a.jpg"]), &directory);
        mirror.get_photo_metadata(SortBy::TakenTime).unwrap();
        let after_first = mirror.inner.downloads();

        MockClock::advance(Duration::from_secs(7 * 60 * 60));
        mirror.get_photo_metadata(SortBy::TakenTime).unwrap();

        assert_eq!(after_first, 1, "the first pass has to fetch it once");
        assert_eq!(
            mirror.inner.downloads(),
            1,
            "nothing about the photo changed, so it must not be fetched again"
        );
        let _ = fs::remove_dir_all(&directory);
    }

    #[test]
    fn a_changed_photo_is_downloaded_again() {
        let directory = temporary_directory("changed");
        let mirror = open(FakeApiClient::with_album(&["a.jpg"]), &directory);
        mirror.get_photo_metadata(SortBy::TakenTime).unwrap();

        mirror
            .inner
            .set_photos(vec![FakePhoto::new("a.jpg").with_fingerprint("v2")]);
        MockClock::advance(Duration::from_secs(7 * 60 * 60));
        mirror.get_photo_metadata(SortBy::TakenTime).unwrap();

        assert_eq!(
            mirror.inner.downloads(),
            2,
            "the server says the contents moved, so the copy is stale"
        );
        let _ = fs::remove_dir_all(&directory);
    }

    /// A transfer that ends early must never replace a good copy, and must never be shown. This
    /// frame's own server drops a session mid-file, so this is a real case, not a hypothetical.
    #[test]
    fn a_download_that_is_not_a_whole_photo_is_discarded() {
        let directory = temporary_directory("truncated");
        let client = FakeApiClient::with_album(&["a.jpg"]);
        client.breaks("a.jpg", b"\xff\xd8not a whole jpeg");
        let mirror = open(client, &directory);

        let photos = mirror.get_photo_metadata(SortBy::TakenTime).unwrap();

        assert!(
            photos.is_empty(),
            "a photo that never arrived whole must not be offered"
        );
        assert!(
            mirror
                .get_photo_bytes(
                    &MirroredPhoto {
                        key: "a.jpg".into()
                    },
                    SourceSize::L
                )
                .is_err(),
            "and must not be readable"
        );
        let _ = fs::remove_dir_all(&directory);
    }

    #[test]
    fn an_empty_download_is_discarded() {
        let directory = temporary_directory("empty-download");
        let client = FakeApiClient::with_album(&["a.jpg"]);
        client.breaks("a.jpg", b"");
        let mirror = open(client, &directory);

        assert!(
            mirror
                .get_photo_metadata(SortBy::TakenTime)
                .unwrap()
                .is_empty(),
            "nothing arrived, so there is nothing to show"
        );
        let _ = fs::remove_dir_all(&directory);
    }

    /// The invariant the whole deletion policy rests on: a listing that failed is not an empty
    /// album.
    #[test]
    fn a_failed_listing_removes_nothing() {
        let directory = temporary_directory("failed-listing");
        let mirror = open(FakeApiClient::with_album(&["a.jpg", "b.jpg"]), &directory);
        mirror_everything(&mirror);

        mirror.inner.listing_fails.store(true, Ordering::Relaxed);
        for _ in 0..5 {
            MockClock::advance(Duration::from_secs(7 * 60 * 60));
            mirror.get_photo_metadata(SortBy::TakenTime).unwrap();
        }

        assert_eq!(
            keys(&mirror.get_photo_metadata(SortBy::TakenTime).unwrap()).len(),
            2,
            "a server that will not answer has not deleted anybody's photos"
        );
        let _ = fs::remove_dir_all(&directory);
    }

    /// Opens a mirror the way the frame does when the web app is running, and hands back the
    /// handle the web app reports its changes through.
    fn open_with_web_app(
        inner: FakeApiClient,
        directory: &Path,
    ) -> (Mirror<FakeApiClient>, AlbumChanges) {
        let album_changes = AlbumChanges::default();
        let mirror = open(inner, directory).with_album_changes(Some(album_changes.clone()));
        (mirror, album_changes)
    }

    /// Lets the web app's spell of changes end, so that the mirror is free to list them
    fn let_the_web_app_settle() {
        MockClock::advance(Policy::default().quiet_after_change);
    }

    /// The reason the web app exists: a photo uploaded through it appears within a pass, not
    /// when the six hour schedule next comes round.
    #[test]
    fn a_photo_uploaded_through_the_web_app_is_mirrored_ahead_of_the_schedule() {
        let directory = temporary_directory("uploaded");
        let (mirror, album_changes) =
            open_with_web_app(FakeApiClient::with_album(&["a.jpg"]), &directory);
        mirror_everything(&mirror);

        mirror.inner.set_album(&["a.jpg", "uploaded.jpg"]);
        album_changes.change().made();
        let_the_web_app_settle();
        let photos = mirror.get_photo_metadata(SortBy::TakenTime).unwrap();

        assert_eq!(keys(&photos), vec!["a.jpg", "uploaded.jpg"]);
        let _ = fs::remove_dir_all(&directory);
    }

    /// The web page uploads a batch one photo after another. Listing after each would list a
    /// whole album per photo, over a server this frame is supposed to be polite to.
    #[test]
    fn a_burst_of_uploads_is_listed_once() {
        let directory = temporary_directory("burst");
        let (mirror, album_changes) =
            open_with_web_app(FakeApiClient::with_album(&["a.jpg"]), &directory);
        mirror_everything(&mirror);
        let before = mirror.inner.listings();

        let quiet = Policy::default().quiet_after_change;
        let batch = ["one.jpg", "two.jpg", "three.jpg"];
        for uploaded in 1..=batch.len() {
            let upload = album_changes.change();
            MockClock::advance(quiet / 2);
            mirror
                .inner
                .set_album(&[&["a.jpg"], &batch[..uploaded]].concat());
            upload.made();
            /* The page sends the next photo straight away, and meanwhile the fetcher keeps asking
             * the mirror for idle work */
            MockClock::advance(quiet / 2);
            while mirror.work_while_idle() {}
        }
        let during = mirror.inner.listings() - before;
        let_the_web_app_settle();
        while mirror.work_while_idle() {}
        MockClock::advance(quiet);
        while mirror.work_while_idle() {}

        assert_eq!(during, 0, "nothing is listed while the batch is arriving");
        assert_eq!(
            mirror.inner.listings() - before,
            1,
            "and the batch is listed once it is in"
        );
        assert_eq!(
            keys(&mirror.get_photo_metadata(SortBy::TakenTime).unwrap()),
            vec!["a.jpg", "one.jpg", "two.jpg", "three.jpg"]
        );
        let _ = fs::remove_dir_all(&directory);
    }

    /// A sequence rebuilt while the new photo is still on its way would leave it out, and it
    /// would wait for the next round after all.
    #[test]
    fn the_slideshow_hears_of_an_upload_only_once_it_is_mirrored() {
        let directory = temporary_directory("announced");
        let album_changes = AlbumChanges::default();
        let policy = Policy {
            /* Idle work then lists and has no time left to download anything in */
            idle_slice: Duration::ZERO,
            ..Policy::default()
        };
        let mirror = Mirror::open(FakeApiClient::with_album(&["a.jpg"]), &directory, policy)
            .unwrap()
            .with_clock(a_known_monday)
            .with_album_changes(Some(album_changes.clone()));
        mirror.get_photo_metadata(SortBy::TakenTime).unwrap();

        mirror.inner.set_album(&["a.jpg", "uploaded.jpg"]);
        album_changes.change().made();
        let_the_web_app_settle();
        mirror.work_while_idle();
        let told_while_downloading = album_changes.take_rebuild();
        mirror.get_photo_metadata(SortBy::TakenTime).unwrap();

        assert!(
            !told_while_downloading,
            "the upload is listed but not here yet"
        );
        assert!(
            album_changes.take_rebuild(),
            "and once it is here, the slideshow is told"
        );
        let _ = fs::remove_dir_all(&directory);
    }

    /// A deletion made through the web app is deliberate, but it still waits out the grace
    /// period before the copy goes: the web app does not write into the mirror, and the listing
    /// it asked for is no more trustworthy than any other. It is the display that has to drop
    /// the photo at once, and it does, because the display sequence is built from the listing.
    #[test]
    fn a_photo_deleted_through_the_web_app_stops_being_shown_after_the_listing() {
        let directory = temporary_directory("deleted");
        let (mirror, album_changes) = open_with_web_app(
            FakeApiClient::with_album(&["a.jpg", "b.jpg", "c.jpg", "deleted.jpg"]),
            &directory,
        );
        mirror_everything(&mirror);

        mirror.inner.set_album(&["a.jpg", "b.jpg", "c.jpg"]);
        album_changes.change().made();
        let_the_web_app_settle();
        while mirror.work_while_idle() {}

        assert!(
            album_changes.take_rebuild(),
            "the slideshow has to rebuild its sequence"
        );
        assert_eq!(
            keys(&mirror.get_photo_metadata(SortBy::TakenTime).unwrap()),
            vec!["a.jpg", "b.jpg", "c.jpg"],
            "and the rebuilt sequence must not hold the deleted photo"
        );
        assert!(
            mirror.lock().index.entries.contains_key("deleted.jpg"),
            "the copy itself stays for the grace period, like any photo missing from a listing"
        );
        let _ = fs::remove_dir_all(&directory);
    }

    /// Mirroring the photo is half of it. The display sequence holds the rest of a round that
    /// can last hours, so the slideshow has to rebuild it for the photo to show up in this one.
    #[test]
    fn a_photo_uploaded_through_the_web_app_joins_the_current_round() {
        let directory = temporary_directory("joins-round");
        let (mirror, album_changes) = open_with_web_app(
            FakeApiClient::with_album(&["a.jpg", "b.jpg", "c.jpg"]),
            &directory,
        );
        mirror_everything(&mirror);
        /* On the server from now on, but not listed until somebody says so */
        mirror
            .inner
            .set_album(&["a.jpg", "b.jpg", "c.jpg", "uploaded.jpg"]);
        let mut slideshow = crate::slideshow::Slideshow::new(
            mirror,
            crate::test_helpers::rand::FakeRandom::default(),
            chrono::Locale::POSIX,
            None,
        )
        .with_album_changes(Some(album_changes.clone()));
        assert_eq!(slideshow.get_next_photo().unwrap().key, "a.jpg");

        /* Uploaded through the web app while a.jpg is on screen */
        album_changes.change().made();
        let_the_web_app_settle();
        while slideshow.work_while_idle() {}
        let mut shown = || slideshow.get_next_photo().unwrap().key;
        let rest_of_the_round: Vec<String> = (0..4).map(|_| shown()).collect();

        assert!(
            rest_of_the_round.contains(&"uploaded.jpg".to_string()),
            "the old round had only b.jpg and c.jpg left, then a new one would have started with \
             a.jpg: {rest_of_the_round:?}"
        );
        let _ = fs::remove_dir_all(&directory);
    }

    #[test]
    fn a_photo_missing_from_one_listing_is_kept() {
        let directory = temporary_directory("missing-once");
        let mirror = open(
            FakeApiClient::with_album(&["a.jpg", "b.jpg", "c.jpg", "d.jpg"]),
            &directory,
        );
        mirror_everything(&mirror);

        mirror.inner.set_album(&["a.jpg", "b.jpg", "c.jpg"]);
        MockClock::advance(Duration::from_secs(7 * 60 * 60));
        mirror.get_photo_metadata(SortBy::TakenTime).unwrap();

        assert!(
            mirror.lock().index.entries.contains_key("d.jpg"),
            "one absence is not evidence enough to throw the only copy away"
        );
        let _ = fs::remove_dir_all(&directory);
    }

    #[test]
    fn a_photo_absent_for_long_enough_is_forgotten() {
        let directory = temporary_directory("forgotten");
        let mirror = open(
            FakeApiClient::with_album(&["a.jpg", "b.jpg", "c.jpg", "d.jpg"]),
            &directory,
        );
        mirror_everything(&mirror);
        mirror.inner.set_album(&["a.jpg", "b.jpg", "c.jpg"]);

        /* Two successful listings it is missing from, and days apart on a clock that is believed */
        MockClock::advance(Duration::from_secs(7 * 60 * 60));
        mirror.get_photo_metadata(SortBy::TakenTime).unwrap();
        let mirror = mirror.with_clock(a_week_later);
        MockClock::advance(Duration::from_secs(7 * 60 * 60));
        mirror.get_photo_metadata(SortBy::TakenTime).unwrap();

        assert!(
            !mirror.lock().index.entries.contains_key("d.jpg"),
            "it has been gone for two listings and a week, so the copy goes too"
        );
        let _ = fs::remove_dir_all(&directory);
    }

    /// RFC 3659 gives no way to tell a complete listing from one truncated while the server is
    /// busy, so a listing that loses a large share of the album is not believed at all.
    #[test]
    fn a_listing_that_loses_most_of_the_album_removes_nothing() {
        let directory = temporary_directory("bulk");
        let mirror = open(
            FakeApiClient::with_album(&["a.jpg", "b.jpg", "c.jpg", "d.jpg"]),
            &directory,
        );
        mirror_everything(&mirror);

        mirror.inner.set_album(&["a.jpg"]);
        let mirror = mirror.with_clock(a_week_later);
        for _ in 0..4 {
            MockClock::advance(Duration::from_secs(7 * 60 * 60));
            mirror.get_photo_metadata(SortBy::TakenTime).unwrap();
        }

        assert_eq!(
            mirror.lock().index.entries.len(),
            4,
            "three quarters of the album vanishing at once is a server fault, not a deletion"
        );
        assert!(
            mirror.status().bulk_guard_tripped,
            "and it has to be visible rather than silent"
        );
        let _ = fs::remove_dir_all(&directory);
    }

    /// After a power cut the clock is restored from a saved stamp and is wrong until a time server
    /// answers -- over the network whose absence the mirror exists to survive.
    #[test]
    fn nothing_is_forgotten_while_the_clock_is_untrusted() {
        let directory = temporary_directory("no-clock");
        let mirror = open(
            FakeApiClient::with_album(&["a.jpg", "b.jpg", "c.jpg", "d.jpg"]),
            &directory,
        );
        mirror_everything(&mirror);

        mirror.inner.set_album(&["a.jpg", "b.jpg", "c.jpg"]);
        let mirror = mirror.with_clock(nobody_knows);
        for _ in 0..6 {
            MockClock::advance(Duration::from_secs(7 * 60 * 60));
            mirror.get_photo_metadata(SortBy::TakenTime).unwrap();
        }

        assert!(
            mirror.lock().index.entries.contains_key("d.jpg"),
            "a frame that does not know the date must not age photos out"
        );
        let _ = fs::remove_dir_all(&directory);
    }

    #[test]
    fn an_index_that_cannot_be_read_is_rebuilt_from_the_photos() {
        let directory = temporary_directory("rebuild");
        {
            let mirror = open(FakeApiClient::with_album(&["a.jpg", "b.jpg"]), &directory);
            mirror_everything(&mirror);
        }
        fs::write(directory.join("index.json"), b"this is not json").unwrap();

        let reopened = open(FakeApiClient::with_album(&["a.jpg", "b.jpg"]), &directory);

        assert_eq!(
            reopened.lock().index.entries.len(),
            2,
            "the file names are the keys, so the index is an optimisation and not the copy itself"
        );
        assert_eq!(
            reopened.inner.downloads(),
            0,
            "and rebuilding it must not cost a single download"
        );
        let _ = fs::remove_dir_all(&directory);
    }

    /// The index is written once per pass, so a power cut between a download and that write leaves
    /// a perfectly good photo nothing knows about.
    #[test]
    fn a_photo_the_index_does_not_mention_is_adopted() {
        let directory = temporary_directory("adopt");
        {
            let mirror = open(FakeApiClient::with_album(&["a.jpg"]), &directory);
            mirror.get_photo_metadata(SortBy::TakenTime).unwrap();
        }
        fs::write(directory.join("photos").join("stowaway.jpg"), PHOTO).unwrap();

        let reopened = open(FakeApiClient::with_album(&["a.jpg"]), &directory);

        assert!(
            reopened.lock().index.entries.contains_key("stowaway.jpg"),
            "a photo on disk is a photo the mirror has, whatever the index says"
        );
        let _ = fs::remove_dir_all(&directory);
    }

    #[test]
    fn what_an_interrupted_pass_left_behind_is_swept() {
        let directory = temporary_directory("sweep");
        let photos = directory.join("photos");
        fs::create_dir_all(&photos).unwrap();
        fs::write(
            photos.join("half-written.jpg.1234.partial"),
            b"half a photo",
        )
        .unwrap();

        let mirror = open(FakeApiClient::with_album(&[]), &directory);

        assert_eq!(
            fs::read_dir(&photos).unwrap().count(),
            0,
            "a temporary file from a pass that never finished is rubbish, not a photo"
        );
        assert_eq!(mirror.lock().index.entries.len(), 0);
        let _ = fs::remove_dir_all(&directory);
    }

    #[test]
    fn an_empty_file_is_never_adopted_as_a_photo() {
        let directory = temporary_directory("empty-file");
        let photos = directory.join("photos");
        fs::create_dir_all(&photos).unwrap();
        fs::write(photos.join("nothing.jpg"), b"").unwrap();

        let mirror = open(FakeApiClient::with_album(&[]), &directory);

        assert!(
            !mirror.lock().index.entries.contains_key("nothing.jpg"),
            "an empty file is the shape a power cut leaves, not a photo"
        );
        let _ = fs::remove_dir_all(&directory);
    }

    #[test]
    fn a_photo_that_keeps_failing_is_left_alone_eventually() {
        let directory = temporary_directory("quarantine");
        let client = FakeApiClient::with_album(&["bad.jpg"]);
        client.breaks("bad.jpg", b"not a photo at all");
        let mirror = open(client, &directory);

        for _ in 0..5 {
            MockClock::advance(Duration::from_secs(7 * 60 * 60));
            mirror.get_photo_metadata(SortBy::TakenTime).unwrap();
        }
        let after_quarantine = mirror.inner.downloads();
        MockClock::advance(Duration::from_secs(7 * 60 * 60));
        mirror.get_photo_metadata(SortBy::TakenTime).unwrap();

        assert!(
            after_quarantine <= 4,
            "it should have stopped trying after a few failures, tried {after_quarantine} times"
        );
        assert_eq!(
            mirror.inner.downloads(),
            after_quarantine,
            "a quarantined photo is not retried on the next pass"
        );
        assert_eq!(mirror.status().quarantined, 1);
        let _ = fs::remove_dir_all(&directory);
    }

    /// Three failures in a row within one pass is not three passes' worth of evidence, and on a
    /// slow server it is three downloads of a file that is broken there.
    #[test]
    fn a_failing_photo_is_tried_once_per_pass() {
        let directory = temporary_directory("once-per-pass");
        let client = FakeApiClient::with_album(&["bad.jpg"]);
        client.breaks("bad.jpg", b"not a photo at all");
        let mirror = open(client, &directory);

        mirror.get_photo_metadata(SortBy::TakenTime).unwrap();
        while mirror.work_while_idle() {}

        assert_eq!(
            mirror.inner.downloads(),
            1,
            "nothing about the photo has changed since the last try, so trying again is waste"
        );
        let _ = fs::remove_dir_all(&directory);
    }

    /// After a power cut the wall clock means nothing until a time server answers, and a broken
    /// file on the server is no less broken for that.
    #[test]
    fn a_photo_that_keeps_failing_is_left_alone_without_a_trusted_clock() {
        let directory = temporary_directory("quarantine-no-clock");
        let client = FakeApiClient::with_album(&["bad.jpg"]);
        client.breaks("bad.jpg", b"not a photo at all");
        let mirror = open(client, &directory).with_clock(nobody_knows);

        for _ in 0..3 {
            MockClock::advance(Duration::from_secs(7 * 60 * 60));
            mirror.get_photo_metadata(SortBy::TakenTime).unwrap();
        }
        MockClock::advance(Duration::from_secs(7 * 60 * 60));
        mirror.get_photo_metadata(SortBy::TakenTime).unwrap();

        assert_eq!(
            mirror.inner.downloads(),
            3,
            "three failed passes are enough to stop trying every pass"
        );
        assert_eq!(mirror.status().quarantined, 1);
        let _ = fs::remove_dir_all(&directory);
    }

    #[test]
    fn a_quarantined_photo_is_tried_again_a_day_later() {
        let directory = temporary_directory("quarantine-expires");
        let client = FakeApiClient::with_album(&["bad.jpg"]);
        client.breaks("bad.jpg", b"not a photo at all");
        let mirror = open(client, &directory).with_clock(nobody_knows);
        for _ in 0..3 {
            MockClock::advance(Duration::from_secs(7 * 60 * 60));
            mirror.get_photo_metadata(SortBy::TakenTime).unwrap();
        }

        /* Passes every seven hours: a day after the third failure is the fourth pass after it */
        for _ in 0..4 {
            MockClock::advance(Duration::from_secs(7 * 60 * 60));
            mirror.get_photo_metadata(SortBy::TakenTime).unwrap();
        }

        assert_eq!(
            mirror.inner.downloads(),
            4,
            "a quarantined photo is retried about once a day, not never and not every pass"
        );
        let _ = fs::remove_dir_all(&directory);
    }

    /// This frame is switched off by pulling the plug, perhaps every evening. A quarantine that a
    /// restart forgets would never outlast three passes on such a frame.
    #[test]
    fn a_quarantined_photo_stays_quarantined_across_a_restart() {
        let directory = temporary_directory("quarantine-restart");
        {
            let client = FakeApiClient::with_album(&["bad.jpg"]);
            client.breaks("bad.jpg", b"not a photo at all");
            let mirror = open(client, &directory);
            for _ in 0..3 {
                MockClock::advance(Duration::from_secs(7 * 60 * 60));
                mirror.get_photo_metadata(SortBy::TakenTime).unwrap();
            }
        }

        let client = FakeApiClient::with_album(&["bad.jpg"]);
        client.breaks("bad.jpg", b"not a photo at all");
        let reopened = open(client, &directory);
        reopened.get_photo_metadata(SortBy::TakenTime).unwrap();

        assert_eq!(
            reopened.inner.downloads(),
            0,
            "a restart is not news about the file, so it is not a reason to fetch it again"
        );
        assert_eq!(reopened.status().quarantined, 1);
        let _ = fs::remove_dir_all(&directory);
    }

    /// A photo fixed on the server should not wait out a day's quarantine to be seen.
    #[test]
    fn a_quarantined_photo_that_changes_is_tried_again_at_once() {
        let directory = temporary_directory("quarantine-changed");
        let client = FakeApiClient::with_album(&["bad.jpg"]);
        client.breaks("bad.jpg", b"not a photo at all");
        let mirror = open(client, &directory);
        for _ in 0..3 {
            MockClock::advance(Duration::from_secs(7 * 60 * 60));
            mirror.get_photo_metadata(SortBy::TakenTime).unwrap();
        }

        mirror
            .inner
            .set_photos(vec![FakePhoto::new("bad.jpg").with_fingerprint("v2")]);
        MockClock::advance(Duration::from_secs(7 * 60 * 60));
        mirror.get_photo_metadata(SortBy::TakenTime).unwrap();

        assert_eq!(
            mirror.inner.downloads(),
            4,
            "the server says the file changed, so the reason for the quarantine may be gone"
        );
        let _ = fs::remove_dir_all(&directory);
    }

    #[test]
    fn one_bad_photo_does_not_stop_the_others_arriving() {
        let directory = temporary_directory("carry-on");
        let client = FakeApiClient::with_album(&["a.jpg", "bad.jpg", "c.jpg"]);
        client.breaks("bad.jpg", b"not a photo at all");
        let mirror = open(client, &directory);

        mirror_everything(&mirror);
        let photos = mirror.get_photo_metadata(SortBy::TakenTime).unwrap();

        assert_eq!(
            keys(&photos),
            vec!["a.jpg", "c.jpg"],
            "the good photos arrive and the bad one is simply absent"
        );
        let _ = fs::remove_dir_all(&directory);
    }

    /// Reported the way a photo that has left the album is reported, so the slideshow skips it
    /// rather than showing an error screen.
    #[test]
    fn a_photo_that_is_not_mirrored_yet_reads_as_not_found() {
        let directory = temporary_directory("not-yet");
        let mirror = open(FakeApiClient::with_album(&[]), &directory);

        let error = mirror
            .get_photo_bytes(
                &MirroredPhoto {
                    key: "unknown.jpg".into(),
                },
                SourceSize::L,
            )
            .expect_err("there is nothing to read");

        assert!(
            error.downcast_ref::<PhotoNotFound>().is_some(),
            "it has to be the error the slideshow already knows how to skip"
        );
        let _ = fs::remove_dir_all(&directory);
    }

    /// A server that will not let us in is fatal only while there is nothing to show.
    #[test]
    fn a_login_failure_is_survivable_once_the_album_is_mirrored() {
        let directory = temporary_directory("login");
        let mirror = open(FakeApiClient::with_album(&["a.jpg"]), &directory);
        mirror.get_photo_metadata(SortBy::TakenTime).unwrap();

        mirror.inner.login_fails.store(true, Ordering::Relaxed);

        assert!(
            mirror.login().is_ok(),
            "the frame has an album to show, so it has no reason to give up"
        );
        let _ = fs::remove_dir_all(&directory);
    }

    #[test]
    fn a_login_failure_with_nothing_mirrored_still_stops_the_frame() {
        let directory = temporary_directory("login-empty");
        let client = FakeApiClient::with_album(&["a.jpg"]);
        client.login_fails.store(true, Ordering::Relaxed);
        let mirror = open(client, &directory);

        assert!(
            mirror.login().is_err(),
            "with nothing to show, a wrong password is still worth reporting"
        );
        let _ = fs::remove_dir_all(&directory);
    }

    #[test]
    fn the_album_is_listed_once_per_interval_rather_than_once_per_call() {
        let directory = temporary_directory("interval");
        let mirror = open(FakeApiClient::with_album(&["a.jpg"]), &directory);

        mirror.get_photo_metadata(SortBy::TakenTime).unwrap();
        MockClock::advance(Duration::from_secs(60));
        mirror.get_photo_metadata(SortBy::TakenTime).unwrap();

        assert_eq!(
            mirror.inner.listings(),
            1,
            "a minute later is not a new pass; the server is asked every six hours"
        );
        let _ = fs::remove_dir_all(&directory);
    }

    /// A blast radius, not a cache policy: a hugely grown album must not fill the card and take the
    /// system down with it, and reaching the limit has to be loud.
    #[test]
    fn the_mirror_stops_before_it_outgrows_its_share_of_the_card() {
        let directory = temporary_directory("full");
        let mirror = open(
            FakeApiClient::with_album(&["a.jpg", "b.jpg", "c.jpg"]),
            &directory,
        )
        .with_free_space(PHOTO.len() as u64 * 3);

        mirror_everything(&mirror);

        assert_eq!(
            mirror.status().bytes,
            PHOTO.len() as u64,
            "a second photo would take it past its share, so it stops at one"
        );
        assert!(mirror.status().out_of_space, "and says so");
        assert_eq!(
            mirror.inner.downloads(),
            2,
            "the pass stops there rather than trying every photo left"
        );
        let _ = fs::remove_dir_all(&directory);
    }

    /// The free space measured at startup no longer includes what the mirror already holds, so a
    /// share of it alone would shrink with every restart until a healthy mirror counted as full.
    #[test]
    fn a_mirror_within_its_share_still_fits_after_a_restart() {
        let directory = temporary_directory("full-after-restart");
        {
            let mirror = open(FakeApiClient::with_album(&["a.jpg", "b.jpg"]), &directory);
            mirror_everything(&mirror);
        }
        /* The card had room for four photos; two are now the mirror's, and half of four is two */
        let reopened = open(FakeApiClient::with_album(&["a.jpg", "b.jpg"]), &directory)
            .with_free_space(PHOTO.len() as u64 * 2);
        reopened.inner.set_photos(vec![
            FakePhoto::new("a.jpg").with_fingerprint("v2"),
            FakePhoto::new("b.jpg"),
        ]);

        mirror_everything(&reopened);

        assert!(
            !reopened.status().out_of_space,
            "replacing a photo it already holds keeps the mirror at its share, not past it"
        );
        assert_eq!(reopened.inner.downloads(), 1);
        let _ = fs::remove_dir_all(&directory);
    }

    /// A frame switched on with nothing mirrored has an empty screen until something arrives, so
    /// the first photo is shown as soon as it lands rather than after a whole slice of filling.
    #[test]
    fn a_cold_mirror_shows_the_first_photo_as_soon_as_it_lands() {
        let directory = temporary_directory("cold-start");
        let mirror = open(
            FakeApiClient::with_album(&["a.jpg", "b.jpg", "c.jpg"]),
            &directory,
        );

        let photos = mirror.get_photo_metadata(SortBy::TakenTime).unwrap();

        assert_eq!(keys(&photos), vec!["a.jpg"]);
        assert_eq!(
            mirror.inner.downloads(),
            1,
            "nothing else is fetched before there is something on the screen"
        );
        let _ = fs::remove_dir_all(&directory);
    }

    /// The fetcher asks for idle work several times a second. A server that is already struggling
    /// must not hear from the frame that often.
    #[test]
    fn a_server_that_is_away_is_not_asked_again_at_once() {
        let directory = temporary_directory("backoff");
        let client = FakeApiClient::with_album(&["a.jpg"]);
        client.listing_fails.store(true, Ordering::Relaxed);
        let mirror = open(client, &directory);

        for _ in 0..100 {
            mirror.work_while_idle();
            MockClock::advance(Duration::from_millis(250));
        }

        assert_eq!(
            mirror.inner.listings(),
            1,
            "25 seconds of idle polling is one failed listing, not a hundred"
        );
        let _ = fs::remove_dir_all(&directory);
    }

    /// A server can answer the listing and then go away. Asking it for every photo left in the
    /// pass, several times a second, is the hammering that backing off the listing prevents.
    #[test]
    fn a_server_that_drops_out_mid_pass_is_not_asked_for_every_photo() {
        let directory = temporary_directory("dropped-mid-pass");
        let client = FakeApiClient::with_album(&["a.jpg", "b.jpg", "c.jpg"]);
        client.downloads_fail.store(true, Ordering::Relaxed);
        let mirror = open(client, &directory);

        mirror.get_photo_metadata(SortBy::TakenTime).unwrap();
        for _ in 0..100 {
            mirror.work_while_idle();
            MockClock::advance(Duration::from_millis(250));
        }

        assert_eq!(
            mirror.inner.downloads(),
            1,
            "one failed download says the server is in trouble; the next waits"
        );
        let _ = fs::remove_dir_all(&directory);
    }

    #[test]
    fn the_album_arrives_once_a_server_that_dropped_out_is_back() {
        let directory = temporary_directory("dropped-and-back");
        let client = FakeApiClient::with_album(&["a.jpg", "b.jpg", "c.jpg"]);
        client.downloads_fail.store(true, Ordering::Relaxed);
        let mirror = open(client, &directory);
        mirror.get_photo_metadata(SortBy::TakenTime).unwrap();

        mirror.inner.downloads_fail.store(false, Ordering::Relaxed);
        MockClock::advance(Duration::from_secs(30 * 60));
        while mirror.work_while_idle() {}

        assert_eq!(
            mirror.lock().index.held().count(),
            2,
            "everything but the photo that already failed this pass arrives without a new listing"
        );
        let _ = fs::remove_dir_all(&directory);
    }

    /// Backing off is politeness, not giving up: the frame has to notice the server coming back.
    #[test]
    fn a_server_that_is_away_is_still_asked_every_half_hour() {
        let directory = temporary_directory("backoff-cap");
        let client = FakeApiClient::with_album(&["a.jpg"]);
        client.listing_fails.store(true, Ordering::Relaxed);
        let mirror = open(client, &directory);

        mirror.work_while_idle();
        for _ in 0..10 {
            MockClock::advance(Duration::from_secs(30 * 60));
            mirror.work_while_idle();
        }
        mirror.inner.listing_fails.store(false, Ordering::Relaxed);
        MockClock::advance(Duration::from_secs(30 * 60));
        while mirror.work_while_idle() {}

        assert_eq!(
            mirror.inner.listings(),
            12,
            "however long it has been away, it is asked again within thirty minutes"
        );
        assert!(
            mirror.lock().index.holds("a.jpg"),
            "and once it answers, the album arrives"
        );
        let _ = fs::remove_dir_all(&directory);
    }

    /// The frame spends most of its life with the display in standby and the fetcher holding a
    /// photo nobody has taken. A mirror that only filled while somebody was watching stopped at 18
    /// photos of 209 on the real device, which is the opposite of what those idle hours are for.
    #[test]
    fn the_mirror_keeps_filling_while_the_frame_is_idle() {
        let directory = temporary_directory("idle-fill");
        let mirror = open(
            FakeApiClient::with_album(&["a.jpg", "b.jpg", "c.jpg", "d.jpg"]),
            &directory,
        );
        /* One slice of filling only, the way the first fetch would do it */
        mirror.fill(Duration::from_secs(0));
        let after_one_slice = mirror.lock().index.held().count();

        while mirror.work_while_idle() {}

        assert!(
            after_one_slice < 4,
            "the test needs the first slice to leave work behind, held {after_one_slice}"
        );
        assert_eq!(
            mirror.lock().index.held().count(),
            4,
            "idle time has to finish the album"
        );
        let _ = fs::remove_dir_all(&directory);
    }

    /// The caller loops on this, so a mirror with nothing left to do has to say so rather than
    /// return instantly for ever -- that would be a spin, and on this hardware a spin is a whole
    /// core for the whole night.
    #[test]
    fn idle_work_reports_when_there_is_nothing_left_to_do() {
        let directory = temporary_directory("idle-nothing");
        let mirror = open(FakeApiClient::with_album(&["a.jpg"]), &directory);
        mirror.get_photo_metadata(SortBy::TakenTime).unwrap();

        while mirror.work_while_idle() {}
        let downloads = mirror.inner.downloads();
        let more = mirror.work_while_idle();

        assert!(
            !more,
            "a complete mirror has nothing to do and must admit it"
        );
        assert_eq!(
            mirror.inner.downloads(),
            downloads,
            "and it must not have fetched anything to find that out"
        );
        let _ = fs::remove_dir_all(&directory);
    }

    /// Idle work is what runs when the display is asleep, so a listing that falls due during the
    /// night has to be picked up without waiting for somebody to walk past.
    #[test]
    fn idle_work_picks_up_photos_added_while_nobody_was_watching() {
        let directory = temporary_directory("idle-listing");
        let mirror = open(FakeApiClient::with_album(&["a.jpg"]), &directory);
        while mirror.work_while_idle() {}

        mirror.inner.set_album(&["a.jpg", "new.jpg"]);
        MockClock::advance(Duration::from_secs(7 * 60 * 60));
        while mirror.work_while_idle() {}

        assert!(
            mirror.lock().index.holds("new.jpg"),
            "a photo added overnight should be there in the morning"
        );
        let _ = fs::remove_dir_all(&directory);
    }

    /* Scaled for the screen */

    fn open_with_screen(
        inner: FakeApiClient,
        directory: &Path,
        screen: (u32, u32),
    ) -> Mirror<FakeApiClient> {
        Mirror::open(inner, directory, Policy::default())
            .expect("a mirror has to open in a fresh directory")
            .with_clock(a_known_monday)
            .with_renderer(Some(Renderer::for_screen(screen)))
    }

    fn edges(bytes: &[u8]) -> (u32, u32) {
        let image = crate::img::load_from_memory(bytes).expect("it has to be an image");
        (image.width(), image.height())
    }

    /// The reason the render tier exists: the display decodes a few megapixels instead of twelve.
    #[test]
    fn a_photo_is_served_scaled_for_the_screen() {
        let directory = temporary_directory("rendered");
        let mirror = open_with_screen(FakeApiClient::with_album(&["a.jpg"]), &directory, (64, 48));
        let photos = mirror.get_photo_metadata(SortBy::TakenTime).unwrap();
        while mirror.work_while_idle() {}

        let served = mirror.get_photo_bytes(&photos[0], SourceSize::L).unwrap();

        let (width, height) = edges(&served);
        assert!(
            width.max(height) <= 64,
            "it should have been scaled to the screen's longest edge, got {width}x{height}"
        );
        assert_ne!(
            served.len(),
            PHOTO.len(),
            "and it must not simply be the original"
        );
        let _ = fs::remove_dir_all(&directory);
    }

    /// Scaling a photo can take seconds on this hardware, and more than a minute in the tail. A
    /// frame with an empty screen shows the original at once and scales it afterwards.
    #[test]
    fn a_cold_mirror_does_not_scale_the_first_photo_before_showing_it() {
        let directory = temporary_directory("cold-start-unrendered");
        let mirror = open_with_screen(
            FakeApiClient::with_album(&["a.jpg", "b.jpg"]),
            &directory,
            (64, 48),
        );

        let photos = mirror.get_photo_metadata(SortBy::TakenTime).unwrap();

        assert_eq!(keys(&photos), vec!["a.jpg"]);
        assert_eq!(
            mirror.status().rendered,
            0,
            "the first photo goes to the screen before anything is scaled"
        );
        let _ = fs::remove_dir_all(&directory);
    }

    /// Until the rendering exists the photo still has to be shown; a tile that is merely not yet
    /// scaled is not a tile that is missing.
    #[test]
    fn the_original_is_served_until_the_rendering_is_made() {
        let directory = temporary_directory("not-rendered-yet");
        let mirror = open_with_screen(FakeApiClient::with_album(&["a.jpg"]), &directory, (64, 48));
        /* Enough budget to download, none to render */
        let photos = {
            mirror.accept_listing(mirror.inner.get_photo_metadata(SortBy::TakenTime).unwrap());
            mirror.fill(Duration::from_secs(30));
            mirror.get_photo_metadata(SortBy::TakenTime).unwrap()
        };
        for file in fs::read_dir(directory.join("renders")).unwrap().flatten() {
            fs::remove_file(file.path()).unwrap();
        }

        let served = mirror.get_photo_bytes(&photos[0], SourceSize::L).unwrap();

        assert_eq!(
            served.len(),
            PHOTO.len(),
            "with no rendering on disk the original is what there is"
        );
        let _ = fs::remove_dir_all(&directory);
    }

    /* The file that may be handed on, e.g. to Home Assistant */

    #[test]
    fn the_rendering_is_the_file_to_share() {
        let directory = temporary_directory("share-rendered");
        let mirror = open_with_screen(FakeApiClient::with_album(&["a.jpg"]), &directory, (64, 48));
        let photos = mirror.get_photo_metadata(SortBy::TakenTime).unwrap();
        while mirror.work_while_idle() {}

        let file = mirror
            .shareable_file(&photos[0])
            .expect("there is a rendering");

        assert!(
            file.starts_with(directory.join("renders")),
            "was {}",
            file.display()
        );
        let _ = fs::remove_dir_all(&directory);
    }

    #[test]
    fn a_photo_small_enough_to_need_no_rendering_is_shared_as_it_is() {
        let directory = temporary_directory("share-small");
        /* A screen bigger than the photo, so no rendering is ever made */
        let mirror = open_with_screen(
            FakeApiClient::with_album(&["a.jpg"]),
            &directory,
            (10_000, 10_000),
        );
        let photos = mirror.get_photo_metadata(SortBy::TakenTime).unwrap();
        while mirror.work_while_idle() {}

        let file = mirror
            .shareable_file(&photos[0])
            .expect("the original is small");

        assert!(
            file.starts_with(directory.join("photos")),
            "was {}",
            file.display()
        );
        let _ = fs::remove_dir_all(&directory);
    }

    #[test]
    fn a_large_photo_without_its_rendering_yet_is_not_shared() {
        let directory = temporary_directory("share-outstanding");
        let mirror = open_with_screen(FakeApiClient::with_album(&["a.jpg"]), &directory, (64, 48));
        let photos = mirror.get_photo_metadata(SortBy::TakenTime).unwrap();
        while mirror.work_while_idle() {}
        for file in fs::read_dir(directory.join("renders")).unwrap().flatten() {
            fs::remove_file(file.path()).unwrap();
        }

        assert_eq!(
            mirror.shareable_file(&photos[0]),
            None,
            "the original would be the whole photo, not something to send every interval"
        );
        let _ = fs::remove_dir_all(&directory);
    }

    /// ADR 0002 says to revisit the render tier if the screen changes. This is that, handled
    /// rather than revisited: the signature moves, so the renderings are remade from the photos
    /// already here, with no download.
    #[test]
    fn a_different_screen_makes_the_renderings_again_without_downloading() {
        let directory = temporary_directory("screen-changed");
        {
            let mirror =
                open_with_screen(FakeApiClient::with_album(&["a.jpg"]), &directory, (64, 48));
            mirror.get_photo_metadata(SortBy::TakenTime).unwrap();
            while mirror.work_while_idle() {}
        }

        let bigger = open_with_screen(
            FakeApiClient::with_album(&["a.jpg"]),
            &directory,
            (200, 150),
        );
        let photos = bigger.get_photo_metadata(SortBy::TakenTime).unwrap();
        while bigger.work_while_idle() {}

        let (width, height) = edges(&bigger.get_photo_bytes(&photos[0], SourceSize::L).unwrap());
        assert!(
            width.max(height) > 64,
            "the rendering should have been remade for the new screen, got {width}x{height}"
        );
        assert_eq!(
            bigger.inner.downloads(),
            0,
            "a rendering is derived from the photo on disk and is never worth a download"
        );
        let _ = fs::remove_dir_all(&directory);
    }

    /// New bytes mean whatever was scaled from the old ones is wrong.
    #[test]
    fn a_changed_photo_is_scaled_again() {
        let directory = temporary_directory("rerender");
        let mirror = open_with_screen(FakeApiClient::with_album(&["a.jpg"]), &directory, (64, 48));
        mirror.get_photo_metadata(SortBy::TakenTime).unwrap();
        while mirror.work_while_idle() {}

        assert!(
            mirror.lock().index.entries["a.jpg"].render.is_some(),
            "the first pass should have scaled it"
        );

        /* Storing fresh bytes directly, because a whole pass would re-render them again straight
         * away and hide the thing being checked: that the old rendering does not survive the new
         * photo even for a moment. */
        let replacement = FakePhoto::new("a.jpg").with_fingerprint("v2");
        mirror.inner.set_photos(vec![replacement.clone()]);
        let facts = mirror.inner.photo_facts(&replacement);
        mirror.fetch_and_store(&replacement, &facts).unwrap();

        assert_eq!(
            mirror.lock().index.entries["a.jpg"].render,
            None,
            "the rendering has to be invalidated the moment the photo behind it changes"
        );
        while mirror.work_while_idle() {}
        assert!(
            mirror.lock().index.entries["a.jpg"].render.is_some(),
            "and then made again from the new bytes"
        );
        let _ = fs::remove_dir_all(&directory);
    }

    /// On the real album a photo from a messaging app re-encoded to 194 KB from 114 KB: bigger
    /// than the original, and a generation of quality worse, for a decode that was already cheap.
    #[test]
    fn a_photo_already_small_enough_is_left_alone() {
        let directory = temporary_directory("already-small");
        let screen = {
            let image = crate::img::load_from_memory(PHOTO).unwrap();
            (image.width() * 4, image.height() * 4)
        };
        let mirror = open_with_screen(FakeApiClient::with_album(&["a.jpg"]), &directory, screen);
        let photos = mirror.get_photo_metadata(SortBy::TakenTime).unwrap();
        while mirror.work_while_idle() {}

        assert_eq!(
            fs::read_dir(directory.join("renders")).unwrap().count(),
            0,
            "there is nothing to gain by re-encoding it, so nothing should have been written"
        );
        assert!(
            mirror.lock().index.entries["a.jpg"].render.is_some(),
            "and it must be marked as considered, or it is reconsidered every pass for ever"
        );
        assert_eq!(
            mirror
                .get_photo_bytes(&photos[0], SourceSize::L)
                .unwrap()
                .len(),
            PHOTO.len(),
            "the original is what gets shown"
        );
        let _ = fs::remove_dir_all(&directory);
    }

    #[test]
    fn a_forgotten_photo_takes_its_rendering_with_it() {
        let directory = temporary_directory("forget-render");
        let mirror = open_with_screen(
            FakeApiClient::with_album(&["a.jpg", "b.jpg", "c.jpg", "d.jpg"]),
            &directory,
            (64, 48),
        );
        mirror.get_photo_metadata(SortBy::TakenTime).unwrap();
        while mirror.work_while_idle() {}

        mirror.inner.set_album(&["a.jpg", "b.jpg", "c.jpg"]);
        MockClock::advance(Duration::from_secs(7 * 60 * 60));
        mirror.get_photo_metadata(SortBy::TakenTime).unwrap();
        let mirror = mirror.with_clock(a_week_later);
        MockClock::advance(Duration::from_secs(7 * 60 * 60));
        mirror.get_photo_metadata(SortBy::TakenTime).unwrap();

        let left: Vec<_> = fs::read_dir(directory.join("renders"))
            .unwrap()
            .flatten()
            .map(|file| file.file_name().to_string_lossy().into_owned())
            .collect();
        assert!(
            !left.contains(&"d.jpg".to_string()),
            "a rendering of a photo that is gone is rubbish, left {left:?}"
        );
        let _ = fs::remove_dir_all(&directory);
    }

    /// A photo the decoder cannot read must not be re-attempted every pass for ever, and must
    /// still be shown.
    #[test]
    fn a_photo_that_cannot_be_scaled_is_still_served() {
        let directory = temporary_directory("unrenderable");
        let mirror = open_with_screen(FakeApiClient::with_album(&["a.jpg"]), &directory, (64, 48));
        mirror.get_photo_metadata(SortBy::TakenTime).unwrap();
        /* Something on disk that is not an image, as a corrupt original would be */
        let file = mirror.file_for("a.jpg").unwrap();
        fs::write(&file, b"not an image at all").unwrap();
        mirror.lock().index.entries.get_mut("a.jpg").unwrap().render = None;

        while mirror.work_while_idle() {}
        let before = mirror.lock().index.entries["a.jpg"].render.clone();
        while mirror.work_while_idle() {}

        assert!(
            before.is_some(),
            "it has to be marked as attempted rather than tried again for ever"
        );
        let served = mirror
            .get_photo_bytes(
                &MirroredPhoto {
                    key: "a.jpg".into(),
                },
                SourceSize::L,
            )
            .expect("the photo is still on disk, so it is still served");
        assert!(!served.is_empty());
        let _ = fs::remove_dir_all(&directory);
    }

    /* Orientation */

    use crate::test_helpers::oriented::{self, Corner};

    /// A mirror holding `photo` as a.jpg, before anything has been scaled from it
    fn mirror_holding(photo: &[u8], directory: &Path) -> Mirror<FakeApiClient> {
        let mirror = open_with_screen(FakeApiClient::with_album(&["a.jpg"]), directory, (32, 24));
        mirror.get_photo_metadata(SortBy::TakenTime).unwrap();
        fs::write(mirror.file_for("a.jpg").unwrap(), photo).unwrap();
        let _ = fs::remove_file(mirror.render_file_for("a.jpg").unwrap());
        mirror.lock().index.entries.get_mut("a.jpg").unwrap().render = None;
        mirror
    }

    fn served(mirror: &Mirror<FakeApiClient>) -> Bytes {
        let photo = MirroredPhoto {
            key: "a.jpg".into(),
        };
        mirror.get_photo_bytes(&photo, SourceSize::L).unwrap()
    }

    /// The screen-sized copy is what the frame shows and what Home Assistant is sent, and neither
    /// would know to turn it. So its pixels are upright, and it says nothing about orientation:
    /// a tag carried over would turn it a second time wherever the tag is honoured.
    #[test]
    fn a_copy_scaled_from_a_tagged_photo_is_upright_and_untagged() {
        let directory = temporary_directory("oriented-render");
        let mirror = mirror_holding(&oriented::jpeg(Some(6)), &directory);

        while mirror.work_while_idle() {}

        let copy = served(&mirror);
        let pixels = oriented::as_stored(&copy);
        assert_eq!(
            (pixels.width(), pixels.height()),
            (16, 32),
            "scaled to the screen's longest edge, and the pixels themselves standing up as 6 says"
        );
        assert_eq!(oriented::red_corner(&pixels), Corner::TopRight);
        assert_eq!(
            oriented::tag_of(&copy),
            image::metadata::Orientation::NoTransforms,
            "a copy of turned pixels must not say to turn it again"
        );
        let _ = fs::remove_dir_all(&directory);
    }

    /// Every copy scaled before orientation was honoured holds the pixels the wrong way round, and
    /// would be served as it is for as long as the photo does not change. Each has to be made again.
    #[test]
    fn a_copy_scaled_before_orientation_was_honoured_is_scaled_again() {
        let directory = temporary_directory("stale-orientation");
        let mirror = mirror_holding(&oriented::jpeg(Some(6)), &directory);
        /* What the previous renderer left behind for this screen: the stored pixels, unturned */
        store(
            &mirror.render_file_for("a.jpg").unwrap(),
            &oriented::jpeg(None),
        )
        .unwrap();
        mirror.lock().index.entries.get_mut("a.jpg").unwrap().render = Some("v2-32-q90".into());

        while mirror.work_while_idle() {}

        let pixels = oriented::as_stored(&served(&mirror));
        assert_eq!((pixels.width(), pixels.height()), (16, 32));
        assert_eq!(oriented::red_corner(&pixels), Corner::TopRight);
        let _ = fs::remove_dir_all(&directory);
    }

    #[test]
    fn the_status_reports_what_is_mirrored() {
        let directory = temporary_directory("status");
        let mirror = open(FakeApiClient::with_album(&["a.jpg", "b.jpg"]), &directory);
        mirror_everything(&mirror);

        let status = mirror.status();

        assert_eq!(status.mirrored, 2);
        assert_eq!(status.listed, Some(2));
        assert_eq!(status.bytes, 2 * PHOTO.len() as u64);
        assert_eq!(status.last_sync_seconds_ago, Some(0));
        assert!(!status.bulk_guard_tripped);
        let _ = fs::remove_dir_all(&directory);
    }
}
