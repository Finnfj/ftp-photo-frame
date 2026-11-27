//! What the frame is doing right now, for anything outside the slideshow loop that wants to know
//!
//! The slideshow loop and the motion thread write here; other threads only ever read. Like
//! [crate::diagnostics], reading must never wait on anything that can be stuck: the lock is held
//! only long enough to copy a few values in or out, and a poisoned lock is read anyway, because
//! the values in it are still the last ones written.

use std::{
    sync::{Mutex, MutexGuard, PoisonError},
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
}

/// A copy of the frame's state at one moment
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Snapshot {
    /// [None] when the frame has no motion sensor
    pub motion: Option<Motion>,
    /// Whether the frame has switched the display on. This is what the frame asked for, not
    /// something read back from the display.
    pub display_on: bool,
    pub settings: Settings,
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
                settings,
            }),
        }
    }

    pub fn snapshot(&self) -> Snapshot {
        *self.lock()
    }

    pub fn set_motion(&self, motion: Motion) {
        self.lock().motion = Some(motion);
    }

    pub fn set_display_on(&self, display_on: bool) {
        self.lock().display_on = display_on;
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
    fn what_is_written_is_what_is_read() {
        let frame_state = FrameState::new(SETTINGS);

        frame_state.set_motion(Motion::Detected);
        frame_state.set_display_on(false);

        let snapshot = frame_state.snapshot();
        assert_eq!(snapshot.motion, Some(Motion::Detected));
        assert!(!snapshot.display_on);
    }
}
