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
        Mutex, MutexGuard, PoisonError,
        mpsc::{self, Receiver, Sender},
    },
    time::Duration,
};

use crate::{cli::Cli, standby::Motion};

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
        self.lock().display_on = display_on;
    }

    pub fn set_display_mode(&self, display_mode: DisplayMode) {
        self.lock().display_mode = display_mode;
    }

    pub fn set_paused(&self, paused: bool) {
        self.lock().paused = paused;
    }

    pub fn set(&self, setting: Setting, value: Duration) {
        let mut state = self.lock();
        state.settings = state.settings.with(setting, value);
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
