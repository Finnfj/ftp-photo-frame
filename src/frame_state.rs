//! What the frame is doing right now, for anything outside the slideshow loop that wants to know
//!
//! The slideshow loop and the motion thread write here; other threads only ever read, and ask for
//! changes through [Commands], which the slideshow loop carries out. Like
//! [crate::diagnostics], reading must never wait on anything that can be stuck: the lock is held
//! only long enough to copy a few values in or out, and a poisoned lock is read anyway, because
//! the values in it are still the last ones written.

use std::{
    fmt,
    ops::RangeInclusive,
    path::PathBuf,
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        mpsc::{self, Receiver, Sender},
    },
    time::{Duration, Instant},
};

use crate::{cli::Cli, standby::Motion};

/// A photo older than this many intervals while the slideshow runs is a stall
const STALL_INTERVALS: u32 = 3;

/// The settings that decide the frame's timing
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Settings {
    /// How long motion stays on after the last movement was seen
    pub motion_hold: Duration,
    /// How long motion has to be clear before the display goes to standby
    pub standby_timeout: Duration,
    /// How long each photo is shown
    pub photo_change_interval: Duration,
}

impl Settings {
    pub fn from_cli(cli: &Cli) -> Self {
        Self {
            motion_hold: cli.motion_hold,
            standby_timeout: cli.motion_sensor_timeout,
            photo_change_interval: cli.photo_change_interval,
        }
    }

    pub fn get(&self, setting: Setting) -> Duration {
        match setting {
            Setting::MotionHold => self.motion_hold,
            Setting::StandbyTimeout => self.standby_timeout,
            Setting::PhotoChangeInterval => self.photo_change_interval,
        }
    }

    pub fn with(mut self, setting: Setting, value: Duration) -> Self {
        match setting {
            Setting::MotionHold => self.motion_hold = value,
            Setting::StandbyTimeout => self.standby_timeout = value,
            Setting::PhotoChangeInterval => self.photo_change_interval = value,
        }
        self
    }
}

/// One of the [Settings], for changing it on its own
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Setting {
    MotionHold,
    StandbyTimeout,
    PhotoChangeInterval,
}

impl Setting {
    pub const ALL: [Setting; 3] = [
        Setting::MotionHold,
        Setting::StandbyTimeout,
        Setting::PhotoChangeInterval,
    ];

    /// The values it may take, in seconds. The command line and Home Assistant both keep to
    /// these, so that neither can set what the other would refuse.
    pub const fn seconds(self) -> RangeInclusive<u64> {
        match self {
            Setting::MotionHold => 0..=600,
            Setting::StandbyTimeout | Setting::PhotoChangeInterval => 5..=3600,
        }
    }

    /// How a remote control refers to it: in MQTT topics and in the web app's requests
    pub const fn key(self) -> &'static str {
        match self {
            Setting::MotionHold => "motion_hold",
            Setting::StandbyTimeout => "standby_timeout",
            Setting::PhotoChangeInterval => "interval",
        }
    }

    /// What it is called where a person reads it: in Home Assistant and on the web app's page
    pub const fn name(self) -> &'static str {
        match self {
            Setting::MotionHold => "Hold time",
            Setting::StandbyTimeout => "Standby timeout",
            Setting::PhotoChangeInterval => "Interval",
        }
    }

    pub fn from_key(key: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|setting| setting.key() == key)
    }

    /// The settings a remote control may change: the motion sensor's only with a motion sensor
    pub fn offered(has_motion_sensor: bool) -> impl Iterator<Item = Setting> {
        Self::ALL
            .into_iter()
            .filter(move |setting| has_motion_sensor || *setting == Setting::PhotoChangeInterval)
    }

    /// A value a remote control sent: a whole number of seconds in [Self::seconds]. Home Assistant
    /// may send "60.0" for 60.
    pub fn seconds_from(self, given: &str) -> Option<Duration> {
        let value: f64 = given.trim().parse().ok()?;
        if !value.is_finite() || value.fract() != 0.0 || value < 0.0 {
            return None;
        }
        let seconds = value as u64;
        self.seconds()
            .contains(&seconds)
            .then(|| Duration::from_secs(seconds))
    }

    /// The command line option that sets it
    pub const fn option(self) -> &'static str {
        match self {
            Setting::MotionHold => "--motion-hold",
            Setting::StandbyTimeout => "--motion-sensor-timeout",
            Setting::PhotoChangeInterval => "--interval",
        }
    }
}

/// Whether the display follows motion, or somebody has set it to stay on or off regardless
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum DisplayMode {
    /// Follows motion, and is always on without a motion sensor
    #[default]
    Automatic,
    On,
    Off,
}

impl DisplayMode {
    pub const ALL: [DisplayMode; 3] = [DisplayMode::Automatic, DisplayMode::On, DisplayMode::Off];

    pub const fn name(self) -> &'static str {
        match self {
            DisplayMode::Automatic => "Automatic",
            DisplayMode::On => "On",
            DisplayMode::Off => "Off",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|mode| mode.name() == name)
    }
}

impl fmt::Display for DisplayMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// Something the slideshow loop is asked to do
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Command {
    SetDisplayMode(DisplayMode),
    SetPaused(bool),
    /// Show the next photo now, rather than when the interval has passed
    NextPhoto,
    Set(Setting, Duration),
}

/// The way into the slideshow loop for anything that wants to control the frame. Independent of
/// where the commands come from: MQTT is one sender, and any other could be another.
pub struct Commands {
    sender: Sender<Command>,
    receiver: Receiver<Command>,
}

impl Default for Commands {
    fn default() -> Self {
        Self::new()
    }
}

impl Commands {
    pub fn new() -> Self {
        let (sender, receiver) = mpsc::channel();
        Self { sender, receiver }
    }

    pub fn sender(&self) -> Sender<Command> {
        self.sender.clone()
    }

    pub fn into_receiver(self) -> Receiver<Command> {
        self.receiver
    }
}

/// What a remote control other than MQTT is handed to control the frame and to see what it is
/// doing
#[derive(Clone, Debug)]
pub struct Control {
    pub state: Arc<FrameState>,
    pub commands: Sender<Command>,
    pub has_motion_sensor: bool,
}

/// The photo on screen
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CurrentPhoto {
    /// Its name as the backend gives it: the path for an FTP album, an ID for the others
    pub key: String,
    /// A file holding it the way it is shown, small enough to hand on, when there is one
    pub file: Option<PathBuf>,
}

/// A copy of the frame's state at one moment
#[derive(Clone, Debug, PartialEq)]
pub struct Snapshot {
    /// [None] when the frame has no motion sensor
    pub motion: Option<Motion>,
    /// Whether the frame has switched the display on. This is what the frame asked for, not
    /// something read back from the display.
    pub display_on: bool,
    pub display_mode: DisplayMode,
    pub paused: bool,
    pub settings: Settings,
    /// [None] before the first photo, and while an error screen is shown
    pub current_photo: Option<CurrentPhoto>,
    /// Since when the slideshow has been running, i.e. the display on and not paused. [None] while
    /// it is not. A stall is measured against this as well as against the photo's age: a frame
    /// waking from standby or resuming from a pause has an old photo on screen for a moment, and
    /// that is not a stall.
    pub running_since: Option<Instant>,
}

impl Snapshot {
    /// The frame has stopped changing photos without anybody asking it to. Not while the display
    /// is off or the slideshow paused, and not before the first photo, which on a fresh album can
    /// take minutes. `last_photo_ago` is how long ago a photo was last shown.
    pub fn is_stalled(&self, now: Instant, last_photo_ago: Option<Duration>) -> bool {
        let limit = self.settings.photo_change_interval * STALL_INTERVALS;
        let (Some(last_photo_ago), Some(running_since)) = (last_photo_ago, self.running_since)
        else {
            return false;
        };
        last_photo_ago > limit && now.saturating_duration_since(running_since) > limit
    }
}

#[derive(Debug)]
pub struct FrameState {
    state: Mutex<Snapshot>,
}

impl FrameState {
    pub fn new(settings: Settings) -> Self {
        Self {
            state: Mutex::new(Snapshot {
                motion: None,
                display_on: true,
                display_mode: DisplayMode::default(),
                paused: false,
                settings,
                current_photo: None,
                running_since: Some(Instant::now()),
            }),
        }
    }

    pub fn snapshot(&self) -> Snapshot {
        self.lock().clone()
    }

    pub fn set_current_photo(&self, current_photo: Option<CurrentPhoto>) {
        self.lock().current_photo = current_photo;
    }

    pub fn set_motion(&self, motion: Motion) {
        self.lock().motion = Some(motion);
    }

    pub fn set_display_on(&self, display_on: bool) {
        let mut state = self.lock();
        state.display_on = display_on;
        Self::note_running(&mut state);
    }

    pub fn set_display_mode(&self, display_mode: DisplayMode) {
        self.lock().display_mode = display_mode;
    }

    pub fn set_paused(&self, paused: bool) {
        let mut state = self.lock();
        state.paused = paused;
        Self::note_running(&mut state);
    }

    pub fn set(&self, setting: Setting, value: Duration) {
        let mut state = self.lock();
        state.settings = state.settings.with(setting, value);
    }

    /// Keeps [Snapshot::running_since] where it was while the slideshow goes on running
    fn note_running(state: &mut Snapshot) {
        if state.display_on && !state.paused {
            state.running_since.get_or_insert_with(Instant::now);
        } else {
            state.running_since = None;
        }
    }

    fn lock(&self) -> MutexGuard<'_, Snapshot> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SETTINGS: Settings = Settings {
        motion_hold: Duration::ZERO,
        standby_timeout: Duration::from_secs(300),
        photo_change_interval: Duration::from_secs(30),
    };

    #[test]
    fn a_new_frame_has_no_motion_and_the_display_on() {
        let snapshot = FrameState::new(SETTINGS).snapshot();

        assert_eq!(snapshot.motion, None);
        assert!(snapshot.display_on);
        assert_eq!(snapshot.settings, SETTINGS);
    }

    #[test]
    fn a_new_frame_follows_motion_and_is_not_paused() {
        let snapshot = FrameState::new(SETTINGS).snapshot();

        assert_eq!(snapshot.display_mode, DisplayMode::Automatic);
        assert!(!snapshot.paused);
    }

    #[test]
    fn a_setting_changes_on_its_own() {
        let frame_state = FrameState::new(SETTINGS);

        frame_state.set(Setting::PhotoChangeInterval, Duration::from_secs(60));

        let settings = frame_state.snapshot().settings;
        assert_eq!(settings.photo_change_interval, Duration::from_secs(60));
        assert_eq!(settings.standby_timeout, SETTINGS.standby_timeout);
    }

    #[test]
    fn display_modes_are_found_by_their_names() {
        for mode in DisplayMode::ALL {
            assert_eq!(DisplayMode::from_name(mode.name()), Some(mode));
        }
        assert_eq!(DisplayMode::from_name("automatic"), None);
    }

    /* The slideshow running, and a stall */

    #[test]
    fn the_slideshow_runs_from_the_start() {
        assert!(FrameState::new(SETTINGS).snapshot().running_since.is_some());
    }

    #[test]
    fn the_slideshow_stops_running_while_the_display_is_off_or_paused() {
        let frame_state = FrameState::new(SETTINGS);

        frame_state.set_display_on(false);
        assert_eq!(frame_state.snapshot().running_since, None);

        frame_state.set_display_on(true);
        frame_state.set_paused(true);
        assert_eq!(frame_state.snapshot().running_since, None);
    }

    #[test]
    fn the_slideshow_runs_afresh_once_it_resumes_and_not_before() {
        let frame_state = FrameState::new(SETTINGS);
        let started = frame_state.snapshot().running_since.unwrap();
        frame_state.set_paused(true);
        std::thread::sleep(Duration::from_millis(2));

        frame_state.set_paused(false);
        let resumed = frame_state.snapshot().running_since.unwrap();
        frame_state.set_display_on(true);

        assert!(
            resumed > started,
            "it has been running only since it resumed"
        );
        assert_eq!(
            frame_state.snapshot().running_since,
            Some(resumed),
            "the display being said to be on again is not a new start"
        );
    }

    const INTERVAL: Duration = SETTINGS.photo_change_interval;

    fn running_since(at: Instant) -> Snapshot {
        Snapshot {
            running_since: Some(at),
            ..FrameState::new(SETTINGS).snapshot()
        }
    }

    #[test]
    fn a_photo_older_than_three_intervals_while_the_slideshow_runs_is_a_stall() {
        let start = Instant::now();
        let later = start + INTERVAL * 4;
        let frame = running_since(start);

        assert!(!frame.is_stalled(later, Some(INTERVAL * 3)));
        assert!(frame.is_stalled(later, Some(INTERVAL * 3 + Duration::from_secs(1))));
    }

    #[test]
    fn there_is_no_stall_before_the_first_photo() {
        let start = Instant::now();

        assert!(!running_since(start).is_stalled(start + INTERVAL * 100, None));
    }

    #[test]
    fn there_is_no_stall_while_the_slideshow_is_not_running() {
        /* The display off, or the slideshow paused */
        let frame = Snapshot {
            running_since: None,
            ..FrameState::new(SETTINGS).snapshot()
        };

        assert!(!frame.is_stalled(Instant::now(), Some(INTERVAL * 100)));
    }

    /// Waking from standby or resuming from a pause leaves an old photo on screen for a moment
    #[test]
    fn an_old_photo_is_no_stall_until_the_slideshow_has_run_for_as_long_as_a_stall_takes() {
        let resumed = Instant::now();
        let frame = running_since(resumed);

        assert!(!frame.is_stalled(resumed, Some(INTERVAL * 100)));
        assert!(!frame.is_stalled(resumed + INTERVAL * 3, Some(INTERVAL * 103)));
        assert!(frame.is_stalled(
            resumed + INTERVAL * 3 + Duration::from_secs(1),
            Some(INTERVAL * 103 + Duration::from_secs(1))
        ));
    }

    /* Settings as a remote control sends them */

    #[test]
    fn a_setting_is_taken_in_whole_seconds_within_its_range() {
        assert_eq!(
            Setting::PhotoChangeInterval.seconds_from("60"),
            Some(Duration::from_secs(60))
        );
        /* What Home Assistant sends for a number */
        assert_eq!(
            Setting::PhotoChangeInterval.seconds_from("60.0"),
            Some(Duration::from_secs(60))
        );
        assert_eq!(Setting::MotionHold.seconds_from("0"), Some(Duration::ZERO));
    }

    #[test]
    fn a_setting_outside_its_range_or_not_a_whole_number_is_refused() {
        for (setting, given) in [
            (Setting::PhotoChangeInterval, "4"),
            (Setting::PhotoChangeInterval, "3601"),
            (Setting::StandbyTimeout, "-5"),
            (Setting::MotionHold, "601"),
            (Setting::MotionHold, "1.5"),
            (Setting::MotionHold, "NaN"),
            (Setting::MotionHold, ""),
        ] {
            assert_eq!(setting.seconds_from(given), None, "{setting:?} {given:?}");
        }
    }

    #[test]
    fn settings_are_found_by_their_keys() {
        for setting in Setting::ALL {
            assert_eq!(Setting::from_key(setting.key()), Some(setting));
        }
        assert_eq!(
            Setting::from_key("interval"),
            Some(Setting::PhotoChangeInterval)
        );
        assert_eq!(Setting::from_key("brightness"), None);
    }

    #[test]
    fn what_is_written_is_what_is_read() {
        let frame_state = FrameState::new(SETTINGS);

        frame_state.set_motion(Motion::Detected);
        frame_state.set_display_on(false);

        let snapshot = frame_state.snapshot();
        assert_eq!(snapshot.motion, Some(Motion::Detected));
        assert!(!snapshot.display_on);
    }
}
