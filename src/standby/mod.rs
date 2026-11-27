//! Seeing whether anybody is around, and switching the display off while nobody is
//!
//! Two halves on two threads. The motion thread reads the sensor and works out **motion** -- on
//! as soon as movement is seen, clear once nothing has moved for the hold time -- and writes it to
//! the [FrameState]. The slideshow loop reads it back through [StandbySwitch] and switches the
//! display to **standby** once motion has been clear for the standby timeout. Keeping the sensor
//! off the slideshow loop means it is read on time even while the loop is busy with a transition.

use std::{sync::Arc, time::Duration};

#[cfg(test)]
use mock_instant::thread_local::Instant;
#[cfg(not(test))]
use std::time::Instant;

use anyhow::Result;

use crate::frame_state::FrameState;
pub use crate::standby::display_power::CommandDisplayPower;

mod display_power;
#[cfg(all(feature = "motion-sensor", target_os = "linux"))]
mod gpio_sensor;

/// How often the motion thread reads the sensor
const POLL_INTERVAL: Duration = Duration::from_millis(200);

/// How long the sensor has to report movement continuously before it is believed, which filters
/// out spurious spikes on its output pin
const DEBOUNCE_DURATION: Duration = Duration::from_millis(500);

/// Isolates the motion sensor hardware for testing
#[cfg_attr(test, mockall::automock)]
pub trait MotionSensor: Send {
    /// True while the sensor signals movement
    fn is_motion_detected(&self) -> Result<bool>;
}

/// Isolates switching the display on and off for testing
#[cfg_attr(test, mockall::automock)]
pub trait DisplayPower {
    fn set(&self, state: PowerState) -> Result<()>;
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PowerState {
    On,
    Standby,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DisplayState {
    Awake,
    Asleep,
}

/// Whether anybody is moving in front of the frame
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Motion {
    /// Movement was seen within the hold time
    Detected,
    /// Nothing has moved for the hold time, since the given moment
    Clear { since: Instant },
    /// The sensor cannot be read. Standby treats this as motion, so that a broken sensor leaves
    /// the display on rather than off; anything reporting motion elsewhere must not.
    Unreadable,
}

/// Creates the motion sensor of the platform. Returns an error, rather than panicking, when the
/// application was built without support for one.
pub fn new_motion_sensor(gpio_pin: u8) -> Result<Box<dyn MotionSensor>> {
    #[cfg(all(feature = "motion-sensor", target_os = "linux"))]
    return Ok(Box::new(gpio_sensor::GpioMotionSensor::new(gpio_pin)?));

    #[cfg(not(all(feature = "motion-sensor", target_os = "linux")))]
    {
        let _ = gpio_pin;
        anyhow::bail!(
            "--motion-sensor-gpio is not supported by this build. Rebuild on Linux with \
             `cargo install syno-photo-frame --features motion-sensor`."
        )
    }
}

/// A motion sensor and a way to switch the display, ready to be started once the frame runs
pub struct Standby(Option<(Box<dyn MotionSensor>, Box<dyn DisplayPower>)>);

impl Standby {
    /// Never switches the display off
    pub const fn disabled() -> Self {
        Self(None)
    }

    pub fn new(sensor: Box<dyn MotionSensor>, display_power: Box<dyn DisplayPower>) -> Self {
        Self(Some((sensor, display_power)))
    }

    /// Whether there is a motion sensor at all, which decides whether motion is reported anywhere
    pub fn has_sensor(&self) -> bool {
        self.0.is_some()
    }

    /// Starts the motion thread, and hands back what the slideshow loop uses to switch the display
    pub fn start(self, frame_state: &Arc<FrameState>) -> Result<StandbySwitch> {
        let Some((sensor, display_power)) = self.0 else {
            return Ok(StandbySwitch::disabled());
        };
        let detector = MotionDetector::new(sensor);
        frame_state.set_motion(detector.motion());

        #[cfg(not(test))]
        {
            let thread_state = Arc::clone(frame_state);
            std::thread::Builder::new()
                .name("motion".to_string())
                .spawn(move || sense_motion(detector, &thread_state))?;
            Ok(StandbySwitch::new(display_power, Arc::clone(frame_state)))
        }

        /* The mock clock is kept per thread, so a motion thread under test would never see time
         * pass. Tests of the whole slideshow therefore have the slideshow loop poll the sensor
         * itself; the motion thread is only the loop in [sense_motion] around the same poll. */
        #[cfg(test)]
        {
            let mut switch = StandbySwitch::new(display_power, Arc::clone(frame_state));
            if let Some(switching) = &mut switch.0 {
                switching.inline = Some(InlinePolling {
                    detector,
                    last_poll: Instant::now(),
                });
            }
            Ok(switch)
        }
    }
}

/// The motion thread: reads the sensor for as long as the process lives
#[cfg(not(test))]
fn sense_motion(mut detector: MotionDetector, frame_state: &FrameState) {
    loop {
        let hold = frame_state.snapshot().settings.motion_hold;
        frame_state.set_motion(detector.poll(Instant::now(), hold));
        std::thread::sleep(POLL_INTERVAL);
    }
}

/// The motion thread's work, done by the slideshow loop instead. Only under test; see
/// [Standby::start].
#[cfg(test)]
struct InlinePolling {
    detector: MotionDetector,
    last_poll: Instant,
}

/// Turns the sensor's output into motion: debounced, then held for the hold time
struct MotionDetector {
    sensor: Box<dyn MotionSensor>,
    /// When the sensor started reporting movement, or [None] while it reports none
    high_since: Option<Instant>,
    /// When movement was last confirmed, i.e. after debouncing
    last_movement: Option<Instant>,
    motion: Motion,
}

impl MotionDetector {
    /// Starts out clear. A frame that has just started counts as having seen nobody yet, so it
    /// goes to standby after the timeout unless somebody moves.
    fn new(sensor: Box<dyn MotionSensor>) -> Self {
        Self {
            sensor,
            high_since: None,
            last_movement: None,
            motion: Motion::Clear {
                since: Instant::now(),
            },
        }
    }

    fn motion(&self) -> Motion {
        self.motion
    }

    fn poll(&mut self, now: Instant, hold: Duration) -> Motion {
        let is_high = match self.sensor.is_motion_detected() {
            Ok(is_high) => is_high,
            Err(error) => {
                if self.motion != Motion::Unreadable {
                    log::error!("Cannot read the motion sensor: {error}");
                }
                self.high_since = None;
                self.motion = Motion::Unreadable;
                return self.motion;
            }
        };
        if self.motion == Motion::Unreadable {
            log::info!("The motion sensor can be read again");
        }

        let is_confirmed = is_high && {
            let high_since = *self.high_since.get_or_insert(now);
            now - high_since >= DEBOUNCE_DURATION
        };
        if !is_high {
            self.high_since = None;
        }
        if is_confirmed {
            self.last_movement = Some(now);
        }

        /* Movement seen on this very poll is motion whatever the hold time, so that a hold of
         * zero still reports it */
        let is_held = is_confirmed
            || self
                .last_movement
                .is_some_and(|last_movement| now - last_movement < hold);
        self.motion = match (is_held, self.motion) {
            (true, _) => Motion::Detected,
            (false, Motion::Clear { since }) => Motion::Clear { since },
            (false, _) => Motion::Clear { since: now },
        };
        self.motion
    }
}

/// Switches the display according to the motion in the [FrameState]. Meant to be updated on
/// every iteration of the slideshow loop.
pub struct StandbySwitch(Option<Switching>);

impl StandbySwitch {
    /// Never switches the display off
    pub const fn disabled() -> Self {
        Self(None)
    }

    fn new(display_power: Box<dyn DisplayPower>, frame_state: Arc<FrameState>) -> Self {
        Self(Some(Switching {
            display_power,
            frame_state,
            state: DisplayState::Awake,
            #[cfg(test)]
            inline: None,
        }))
    }

    /// Switches the display when it is time to.
    ///
    /// Errors are logged rather than propagated: a display that refuses to be switched is no
    /// reason to stop a running slideshow.
    pub fn update(&mut self) -> DisplayState {
        match &mut self.0 {
            Some(switching) => switching.update(),
            None => DisplayState::Awake,
        }
    }
}

impl Drop for StandbySwitch {
    /// Leaving a switched off display behind would look like a broken frame
    fn drop(&mut self) {
        if let Some(switching) = &mut self.0
            && switching.state == DisplayState::Asleep
        {
            switching.switch(DisplayState::Awake);
        }
    }
}

struct Switching {
    display_power: Box<dyn DisplayPower>,
    frame_state: Arc<FrameState>,
    state: DisplayState,
    #[cfg(test)]
    inline: Option<InlinePolling>,
}

impl Switching {
    fn update(&mut self) -> DisplayState {
        let now = Instant::now();
        #[cfg(test)]
        self.poll_inline(now);

        let snapshot = self.frame_state.snapshot();
        let is_nobody_there = match snapshot.motion {
            Some(Motion::Clear { since }) => now - since >= snapshot.settings.standby_timeout,
            /* An unreadable sensor counts as motion, so that it leaves the display on */
            Some(Motion::Detected | Motion::Unreadable) | None => false,
        };
        match (self.state, is_nobody_there) {
            (DisplayState::Awake, true) => self.switch(DisplayState::Asleep),
            (DisplayState::Asleep, false) => self.switch(DisplayState::Awake),
            _ => (),
        }
        self.state
    }

    #[cfg(test)]
    fn poll_inline(&mut self, now: Instant) {
        let Some(inline) = &mut self.inline else {
            return;
        };
        if now - inline.last_poll < POLL_INTERVAL {
            return;
        }
        inline.last_poll = now;
        let hold = self.frame_state.snapshot().settings.motion_hold;
        self.frame_state.set_motion(inline.detector.poll(now, hold));
    }

    fn switch(&mut self, state: DisplayState) {
        let power_state = match state {
            DisplayState::Awake => PowerState::On,
            DisplayState::Asleep => PowerState::Standby,
        };
        log::info!("Switching the display to {power_state:?}");
        if let Err(error) = self.display_power.set(power_state) {
            log::error!("Cannot switch the display: {error}");
        }
        /* Recorded even when switching failed, so that a command which does not work is not run
         * again on every iteration of the slideshow loop */
        self.state = state;
        self.frame_state
            .set_display_on(state == DisplayState::Awake);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use mock_instant::thread_local::MockClock;
    use mockall::{Sequence, predicate::eq};

    use crate::frame_state::Settings;

    const TIMEOUT: Duration = Duration::from_secs(300);

    fn settings(hold: Duration) -> Settings {
        Settings {
            motion_hold: hold,
            standby_timeout: TIMEOUT,
            photo_change_interval: Duration::from_secs(30),
        }
    }

    /// Both halves on the test's own thread, so that the mock clock drives them together
    struct Frame {
        detector: MotionDetector,
        switch: StandbySwitch,
        frame_state: Arc<FrameState>,
    }

    impl Frame {
        fn new(sensor: Box<dyn MotionSensor>, display_power: MockDisplayPower) -> Self {
            Self::with_hold(sensor, display_power, Duration::ZERO)
        }

        fn with_hold(
            sensor: Box<dyn MotionSensor>,
            display_power: MockDisplayPower,
            hold: Duration,
        ) -> Self {
            MockClock::set_time(Duration::ZERO);
            let frame_state = Arc::new(FrameState::new(settings(hold)));
            let detector = MotionDetector::new(sensor);
            frame_state.set_motion(detector.motion());
            let switch = StandbySwitch::new(Box::new(display_power), Arc::clone(&frame_state));
            Self {
                detector,
                switch,
                frame_state,
            }
        }

        /// One round of the motion thread followed by one of the slideshow loop
        fn step(&mut self) -> DisplayState {
            MockClock::advance(POLL_INTERVAL);
            let hold = self.frame_state.snapshot().settings.motion_hold;
            let motion = self.detector.poll(Instant::now(), hold);
            self.frame_state.set_motion(motion);
            self.switch.update()
        }

        /// Steps until the mock clock reads `time`, and reports the display state at that moment
        fn run_until(&mut self, time: Duration) -> DisplayState {
            let mut state = self.switch.update();
            while MockClock::time() < time {
                state = self.step();
            }
            state
        }

        fn motion(&self) -> Option<Motion> {
            self.frame_state.snapshot().motion
        }
    }

    fn motion_sensor(
        is_motion_detected: impl Fn() -> Result<bool> + Send + 'static,
    ) -> Box<dyn MotionSensor> {
        let mut sensor = MockMotionSensor::new();
        sensor.expect_is_motion_detected().returning(move || {
            let is_motion_detected = &is_motion_detected;
            is_motion_detected()
        });
        Box::new(sensor)
    }

    /// Movement in front of the sensor from the start until `until`
    fn movement_until(until: Duration) -> Box<dyn MotionSensor> {
        motion_sensor(move || Ok(MockClock::time() < until))
    }

    fn at(millis: u64) -> Duration {
        Duration::from_millis(millis)
    }

    /// Standby switches the display back on when it is dropped, which tests ending in standby have
    /// to allow for
    fn expect_restore_on_drop(display_power: &mut MockDisplayPower) {
        display_power
            .expect_set()
            .with(eq(PowerState::On))
            .times(1)
            .returning(|_| Ok(()));
    }

    fn expect_standby_once(display_power: &mut MockDisplayPower) {
        display_power
            .expect_set()
            .with(eq(PowerState::Standby))
            .times(1)
            .returning(|_| Ok(()));
    }

    #[test]
    fn when_no_motion_is_seen_for_the_timeout_then_the_display_is_switched_to_standby() {
        let mut display_power = MockDisplayPower::new();
        expect_standby_once(&mut display_power);
        expect_restore_on_drop(&mut display_power);
        let mut frame = Frame::new(motion_sensor(|| Ok(false)), display_power);

        assert_eq!(
            frame.run_until(TIMEOUT - POLL_INTERVAL),
            DisplayState::Awake,
            "the display must stay on until the timeout has passed"
        );
        assert_eq!(frame.step(), DisplayState::Asleep);
        assert!(!frame.frame_state.snapshot().display_on);
    }

    #[test]
    fn when_motion_is_detected_during_standby_then_the_display_is_switched_on() {
        let mut sequence = Sequence::new();
        let mut display_power = MockDisplayPower::new();
        display_power
            .expect_set()
            .with(eq(PowerState::Standby))
            .times(1)
            .in_sequence(&mut sequence)
            .returning(|_| Ok(()));
        display_power
            .expect_set()
            .with(eq(PowerState::On))
            .times(1)
            .in_sequence(&mut sequence)
            .returning(|_| Ok(()));
        /* Movement only after the display went to standby */
        let sensor = motion_sensor(|| Ok(MockClock::time() > TIMEOUT));
        let mut frame = Frame::new(sensor, display_power);

        assert_eq!(frame.run_until(TIMEOUT), DisplayState::Asleep);
        assert_eq!(
            /* Comfortably more than the debounce duration, which needs several polls */
            frame.run_until(TIMEOUT + DEBOUNCE_DURATION * 2),
            DisplayState::Awake
        );
        assert!(frame.frame_state.snapshot().display_on);
    }

    #[test]
    fn when_movement_is_shorter_than_the_debounce_duration_then_it_is_ignored() {
        let mut display_power = MockDisplayPower::new();
        expect_standby_once(&mut display_power);
        expect_restore_on_drop(&mut display_power);
        /* A single spike on the sensor's output, in the middle of an otherwise quiet period */
        let sensor = motion_sensor(|| Ok(MockClock::time() == POLL_INTERVAL * 2));
        let mut frame = Frame::new(sensor, display_power);

        assert_eq!(frame.run_until(POLL_INTERVAL * 3), DisplayState::Awake);
        assert!(matches!(frame.motion(), Some(Motion::Clear { .. })));
        assert_eq!(frame.run_until(TIMEOUT), DisplayState::Asleep);
    }

    #[test]
    fn with_a_hold_time_motion_stays_on_after_the_movement_stops() {
        let hold = Duration::from_secs(60);
        /* Polled from 0.2 s on, so movement is confirmed, and last seen, at 0.8 s */
        let mut frame = Frame::with_hold(movement_until(at(1_000)), MockDisplayPower::new(), hold);

        frame.run_until(at(800));
        assert_eq!(frame.motion(), Some(Motion::Detected));
        frame.run_until(at(60_600));
        assert_eq!(
            frame.motion(),
            Some(Motion::Detected),
            "motion must stay on for the hold time after the last movement"
        );
        frame.run_until(at(60_800));
        assert_eq!(
            frame.motion(),
            Some(Motion::Clear {
                since: Instant::now()
            })
        );
    }

    #[test]
    fn without_a_hold_time_motion_clears_as_soon_as_the_movement_stops() {
        let mut frame = Frame::new(movement_until(at(1_000)), MockDisplayPower::new());

        frame.run_until(at(800));
        assert_eq!(frame.motion(), Some(Motion::Detected));
        frame.run_until(at(1_000));
        assert_eq!(
            frame.motion(),
            Some(Motion::Clear {
                since: Instant::now()
            })
        );
    }

    #[test]
    fn standby_is_timed_from_when_motion_clears() {
        /* The example from the issue: hold 60 s, timeout 300 s. The last movement is seen at
         * 0.8 s, motion clears at 60.8 s, and standby follows at 360.8 s. */
        let mut display_power = MockDisplayPower::new();
        expect_standby_once(&mut display_power);
        expect_restore_on_drop(&mut display_power);
        let hold = Duration::from_secs(60);
        let mut frame = Frame::with_hold(movement_until(at(1_000)), display_power, hold);

        assert_eq!(frame.run_until(at(360_600)), DisplayState::Awake);
        assert_eq!(frame.run_until(at(360_800)), DisplayState::Asleep);
    }

    #[test]
    fn when_the_sensor_cannot_be_read_then_motion_is_unreadable_and_the_display_stays_on() {
        let mut display_power = MockDisplayPower::new();
        display_power.expect_set().never();
        let sensor = motion_sensor(|| anyhow::bail!("GPIO is unavailable"));
        let mut frame = Frame::new(sensor, display_power);

        assert_eq!(frame.run_until(TIMEOUT * 2), DisplayState::Awake);
        assert_eq!(frame.motion(), Some(Motion::Unreadable));
    }

    #[test]
    fn when_the_sensor_can_be_read_again_then_motion_clears_from_that_moment() {
        let sensor = motion_sensor(|| {
            if MockClock::time() < at(10_000) {
                anyhow::bail!("GPIO is unavailable")
            }
            Ok(false)
        });
        let mut frame = Frame::new(sensor, MockDisplayPower::new());

        frame.run_until(at(10_000));
        assert_eq!(
            frame.motion(),
            Some(Motion::Clear {
                since: Instant::now()
            })
        );
    }

    #[test]
    fn when_standby_is_disabled_then_the_display_is_never_switched() {
        let mut switch = StandbySwitch::disabled();

        MockClock::advance(TIMEOUT * 2);
        assert_eq!(switch.update(), DisplayState::Awake);
    }

    #[test]
    fn when_dropped_during_standby_then_the_display_is_switched_back_on() {
        let mut sequence = Sequence::new();
        let mut display_power = MockDisplayPower::new();
        display_power
            .expect_set()
            .with(eq(PowerState::Standby))
            .times(1)
            .in_sequence(&mut sequence)
            .returning(|_| Ok(()));
        display_power
            .expect_set()
            .with(eq(PowerState::On))
            .times(1)
            .in_sequence(&mut sequence)
            .returning(|_| Ok(()));
        let mut frame = Frame::new(motion_sensor(|| Ok(false)), display_power);

        assert_eq!(frame.run_until(TIMEOUT), DisplayState::Asleep);

        /* Expectations are verified when the mock is dropped together with the switch */
        drop(frame);
    }

    #[test]
    fn when_the_display_cannot_be_switched_then_it_is_not_attempted_again() {
        let mut display_power = MockDisplayPower::new();
        display_power
            .expect_set()
            .with(eq(PowerState::Standby))
            .times(1)
            .returning(|_| anyhow::bail!("vcgencmd not found"));
        /* Switching back on when dropped is attempted regardless */
        display_power
            .expect_set()
            .with(eq(PowerState::On))
            .returning(|_| Ok(()));
        let mut frame = Frame::new(motion_sensor(|| Ok(false)), display_power);

        assert_eq!(frame.run_until(TIMEOUT), DisplayState::Asleep);
        for _ in 0..5 {
            assert_eq!(frame.step(), DisplayState::Asleep);
        }
    }
}
