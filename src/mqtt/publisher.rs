//! What the frame publishes to Home Assistant, and when
//!
//! No I/O here: every method takes the moment and the state it should act on and returns the
//! messages to send, so that the whole of what Home Assistant sees can be tested without a broker.
//! The topics and the discovery payload follow Home Assistant's MQTT device discovery
//! (<https://www.home-assistant.io/integrations/mqtt/>), see ADR 0003.

use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::{diagnostics, frame_state, standby::Motion};

/// How often the diagnostic sensors are published. They change slowly, and every message costs
/// airtime on the frame's Wi-Fi.
pub const DIAGNOSTICS_INTERVAL: Duration = Duration::from_secs(60);

/// A photo older than this many intervals while the display is on is a stall
const STALL_INTERVALS: u32 = 3;

const ONLINE: &str = "online";
const OFFLINE: &str = "offline";
const ON: &str = "ON";
const OFF: &str = "OFF";

/// A message to send to the broker
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Message {
    pub topic: String,
    pub payload: Vec<u8>,
    /// Retained, so that Home Assistant gets the last value straight after its own restart
    pub retain: bool,
}

impl Message {
    fn retained(topic: &str, payload: impl Into<Vec<u8>>) -> Self {
        Self {
            topic: topic.to_string(),
            payload: payload.into(),
            retain: true,
        }
    }
}

/// Who the frame is in Home Assistant
#[derive(Clone, Debug)]
pub struct Device {
    /// Only `[a-zA-Z0-9_-]`, because it is part of topics and of the discovery topic's object ID
    pub id: String,
    pub name: String,
    pub version: String,
}

#[derive(Clone, Debug)]
struct Topics {
    discovery: String,
    home_assistant_status: String,
    availability: String,
    motion: String,
    motion_availability: String,
    display: String,
    stalled: String,
    diagnostics: String,
}

impl Topics {
    fn new(discovery_prefix: &str, device_id: &str) -> Self {
        let base = format!("syno-photo-frame/{device_id}");
        Self {
            discovery: format!("{discovery_prefix}/device/{device_id}/config"),
            home_assistant_status: format!("{discovery_prefix}/status"),
            availability: format!("{base}/availability"),
            motion: format!("{base}/motion"),
            motion_availability: format!("{base}/motion/availability"),
            display: format!("{base}/display"),
            stalled: format!("{base}/stalled"),
            diagnostics: format!("{base}/diagnostics"),
        }
    }
}

/// What was last sent, so that states are only published when they change
#[derive(Debug, Default)]
struct Published {
    motion: Option<&'static str>,
    motion_available: Option<bool>,
    display_on: Option<bool>,
    stalled: Option<bool>,
}

pub struct Publisher {
    device: Device,
    topics: Topics,
    has_motion_sensor: bool,
    published: Published,
    /// When the display was last seen to come on, which a stall is measured against as well: a
    /// frame waking from standby has an old photo on screen for a moment, and that is not a stall
    display_on_since: Option<Instant>,
    next_diagnostics: Instant,
    /// When to send discovery and every state again, after Home Assistant came back online
    republish_at: Option<Instant>,
}

/// The frame's state at one moment, as the publisher needs it
pub struct Reading<'a> {
    pub frame: &'a frame_state::Snapshot,
    pub diagnostics: &'a diagnostics::Snapshot,
}

impl Publisher {
    pub fn new(device: Device, discovery_prefix: &str, has_motion_sensor: bool) -> Self {
        let topics = Topics::new(discovery_prefix, &device.id);
        Self {
            device,
            topics,
            has_motion_sensor,
            published: Published::default(),
            display_on_since: None,
            next_diagnostics: Instant::now(),
            republish_at: None,
        }
    }

    /// The topic Home Assistant announces itself on, which the frame subscribes to
    pub fn home_assistant_status_topic(&self) -> &str {
        &self.topics.home_assistant_status
    }

    /// The message the broker publishes when the frame drops off without saying goodbye
    pub fn last_will(&self) -> Message {
        Message::retained(&self.topics.availability, OFFLINE)
    }

    /// Everything, after (re)connecting: the session may be new, so nothing can be assumed to be
    /// known on the other side
    pub fn on_connected(&mut self, now: Instant, reading: &Reading) -> Vec<Message> {
        self.republish_at = None;
        self.published = Published::default();
        self.next_diagnostics = now;
        let mut messages = vec![
            Message::retained(&self.topics.discovery, self.discovery_payload().to_string()),
            Message::retained(&self.topics.availability, ONLINE),
        ];
        messages.extend(self.on_tick(now, reading));
        messages
    }

    /// Home Assistant has (re)started and asks devices to announce themselves. Its docs recommend
    /// a random delay, so that a house full of devices does not answer at once.
    pub fn on_home_assistant_online(&mut self, now: Instant, delay: Duration) {
        self.republish_at = Some(now + delay);
    }

    /// Whatever changed since the last call, plus the diagnostics when they are due
    pub fn on_tick(&mut self, now: Instant, reading: &Reading) -> Vec<Message> {
        if self.republish_at.is_some_and(|at| now >= at) {
            return self.on_connected(now, reading);
        }

        let mut messages = Vec::new();
        let frame = reading.frame;

        if self.has_motion_sensor {
            let (motion, available) = match frame.motion {
                Some(Motion::Detected) => (Some(ON), true),
                Some(Motion::Clear { .. }) => (Some(OFF), true),
                /* The last known state stays as it is; Home Assistant shows it unavailable */
                Some(Motion::Unreadable) => (None, false),
                None => (None, true),
            };
            if self.published.motion_available != Some(available) {
                self.published.motion_available = Some(available);
                let payload = if available { ONLINE } else { OFFLINE };
                messages.push(Message::retained(&self.topics.motion_availability, payload));
            }
            if let Some(motion) = motion
                && self.published.motion != Some(motion)
            {
                self.published.motion = Some(motion);
                messages.push(Message::retained(&self.topics.motion, motion));
            }
        }

        if frame.display_on {
            self.display_on_since.get_or_insert(now);
        } else {
            self.display_on_since = None;
        }
        if self.published.display_on != Some(frame.display_on) {
            self.published.display_on = Some(frame.display_on);
            messages.push(Message::retained(
                &self.topics.display,
                on_off(frame.display_on),
            ));
        }

        let stalled = self.is_stalled(now, reading);
        if self.published.stalled != Some(stalled) {
            self.published.stalled = Some(stalled);
            messages.push(Message::retained(&self.topics.stalled, on_off(stalled)));
        }

        if now >= self.next_diagnostics {
            self.next_diagnostics = now + DIAGNOSTICS_INTERVAL;
            messages.push(Message::retained(
                &self.topics.diagnostics,
                diagnostics_payload(reading.diagnostics).to_string(),
            ));
        }
        messages
    }

    /// Said before a clean disconnect, which deletes the last will at the broker
    pub fn on_stopping(&self) -> Message {
        Message::retained(&self.topics.availability, OFFLINE)
    }

    /// The frame has stopped changing photos without anybody asking it to. Not while the display
    /// is off, and not before the first photo, which on a fresh album can take minutes.
    fn is_stalled(&self, now: Instant, reading: &Reading) -> bool {
        let limit = reading.frame.settings.photo_change_interval * STALL_INTERVALS;
        let Some(last_photo) = &reading.diagnostics.last_photo_shown else {
            return false;
        };
        let Some(display_on_since) = self.display_on_since else {
            return false;
        };
        last_photo.ago > limit && now.saturating_duration_since(display_on_since) > limit
    }

    fn discovery_payload(&self) -> Value {
        let id = &self.device.id;
        let unique_id = |component: &str| format!("syno_photo_frame_{id}_{component}");
        let diagnostic = |component: &str, name: &str, extra: Value| {
            let mut config = json!({
                "p": "sensor",
                "name": name,
                "unique_id": unique_id(component),
                "state_topic": self.topics.diagnostics,
                "value_template": format!("{{{{ value_json.{component} }}}}"),
                "entity_category": "diagnostic",
                "state_class": "measurement",
            });
            merge(&mut config, extra);
            config
        };

        let mut components = json!({
            "display": {
                "p": "binary_sensor",
                "name": "Display",
                "unique_id": unique_id("display"),
                "device_class": "power",
                "state_topic": self.topics.display,
            },
            "stalled": {
                "p": "binary_sensor",
                "name": "Stalled",
                "unique_id": unique_id("stalled"),
                "device_class": "problem",
                "entity_category": "diagnostic",
                "state_topic": self.topics.stalled,
            },
            "last_photo_change": diagnostic(
                "last_photo_change",
                "Last photo change",
                json!({ "device_class": "duration", "unit_of_measurement": "s" }),
            ),
            "album_age": diagnostic(
                "album_age",
                "Album age",
                json!({ "device_class": "duration", "unit_of_measurement": "s" }),
            ),
            "album_photos": diagnostic(
                "album_photos",
                "Album size",
                json!({ "unit_of_measurement": "photos" }),
            ),
            "mirrored_photos": diagnostic(
                "mirrored_photos",
                "Photos mirrored",
                json!({ "unit_of_measurement": "photos" }),
            ),
            "rendered_photos": diagnostic(
                "rendered_photos",
                "Photos rendered",
                json!({ "unit_of_measurement": "photos" }),
            ),
            "mirror_size": diagnostic(
                "mirror_size",
                "Mirror size",
                json!({ "device_class": "data_size", "unit_of_measurement": "B" }),
            ),
        });
        if self.has_motion_sensor {
            components["motion"] = json!({
                "p": "binary_sensor",
                "name": "Motion",
                "unique_id": unique_id("motion"),
                "device_class": "motion",
                "state_topic": self.topics.motion,
                /* Unavailable while the frame is away, and also while the sensor cannot be read:
                 * reporting motion from a broken sensor would fire automations for nobody */
                "availability": [
                    { "topic": self.topics.availability },
                    { "topic": self.topics.motion_availability },
                ],
                "availability_mode": "all",
            });
        }

        json!({
            "dev": {
                "ids": [format!("syno_photo_frame_{id}")],
                "name": self.device.name,
                "mdl": "Photo frame",
                "sw": self.device.version,
            },
            "o": {
                "name": "syno-photo-frame",
                "sw": self.device.version,
                "url": "https://github.com/Finnfj/ftp-photo-frame",
            },
            "availability": [{ "topic": self.topics.availability }],
            "qos": 1,
            "cmps": components,
        })
    }
}

/// Ages and counts only, never a date: the device has no real-time clock and is wrong about the
/// date after every power cut. `null` is shown as unknown in Home Assistant.
fn diagnostics_payload(snapshot: &diagnostics::Snapshot) -> Value {
    let mirror = snapshot.mirror.as_ref();
    json!({
        "last_photo_change": snapshot.last_photo_shown.as_ref().map(|event| event.ago.as_secs()),
        "album_age": mirror.and_then(|mirror| mirror.last_sync_seconds_ago),
        "album_photos": mirror.and_then(|mirror| mirror.listed).or(snapshot.album_photos),
        "mirrored_photos": mirror.map(|mirror| mirror.held),
        "rendered_photos": mirror.map(|mirror| mirror.rendered),
        "mirror_size": mirror.map(|mirror| mirror.bytes),
    })
}

fn on_off(on: bool) -> &'static str {
    if on { ON } else { OFF }
}

fn merge(into: &mut Value, from: Value) {
    if let (Value::Object(into), Value::Object(from)) = (into, from) {
        into.extend(from);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::{
        diagnostics::{AgedEvent, MirrorReport},
        frame_state::Settings,
    };

    const INTERVAL: Duration = Duration::from_secs(30);

    fn device() -> Device {
        Device {
            id: "display".to_string(),
            name: "Photo frame (display)".to_string(),
            version: "1.2.3".to_string(),
        }
    }

    fn publisher(has_motion_sensor: bool) -> Publisher {
        Publisher::new(device(), "homeassistant", has_motion_sensor)
    }

    fn frame(motion: Option<Motion>, display_on: bool) -> frame_state::Snapshot {
        frame_state::Snapshot {
            motion,
            display_on,
            settings: Settings {
                motion_hold: Duration::ZERO,
                standby_timeout: Duration::from_secs(300),
                photo_change_interval: INTERVAL,
            },
        }
    }

    fn diagnostics(last_photo_ago: Option<Duration>) -> diagnostics::Snapshot {
        diagnostics::Snapshot {
            uptime: Duration::from_secs(1000),
            threads: vec![],
            last_photo_shown: last_photo_ago.map(|ago| AgedEvent {
                what: "a photo".to_string(),
                ago,
            }),
            last_photo_fetched: None,
            album_photos: None,
            waiting_for_a_photo: false,
            mirror: None,
        }
    }

    fn tick(
        publisher: &mut Publisher,
        now: Instant,
        frame: &frame_state::Snapshot,
        diagnostics: &diagnostics::Snapshot,
    ) -> Vec<Message> {
        publisher.on_tick(now, &Reading { frame, diagnostics })
    }

    fn connect(
        publisher: &mut Publisher,
        now: Instant,
        frame: &frame_state::Snapshot,
        diagnostics: &diagnostics::Snapshot,
    ) -> Vec<Message> {
        publisher.on_connected(now, &Reading { frame, diagnostics })
    }

    fn payload_on<'a>(messages: &'a [Message], topic: &str) -> Option<&'a str> {
        messages
            .iter()
            .find(|message| message.topic == topic)
            .map(|message| std::str::from_utf8(&message.payload).unwrap())
    }

    fn discovery(messages: &[Message]) -> Value {
        serde_json::from_str(payload_on(messages, "homeassistant/device/display/config").unwrap())
            .unwrap()
    }

    fn clear() -> Option<Motion> {
        Some(Motion::Clear {
            since: mock_instant::thread_local::Instant::now(),
        })
    }

    /* Discovery */

    #[test]
    fn on_connecting_the_device_is_announced_and_said_to_be_online() {
        let mut publisher = publisher(true);

        let messages = connect(
            &mut publisher,
            Instant::now(),
            &frame(clear(), true),
            &diagnostics(None),
        );

        assert_eq!(messages[0].topic, "homeassistant/device/display/config");
        assert_eq!(
            payload_on(&messages, "syno-photo-frame/display/availability"),
            Some("online")
        );
        assert!(messages.iter().all(|message| message.retain));
    }

    #[test]
    fn the_discovery_payload_has_what_device_discovery_requires() {
        let mut publisher = publisher(true);

        let payload = discovery(&connect(
            &mut publisher,
            Instant::now(),
            &frame(clear(), true),
            &diagnostics(None),
        ));

        assert_eq!(payload["dev"]["name"], "Photo frame (display)");
        assert_eq!(payload["dev"]["ids"][0], "syno_photo_frame_display");
        assert_eq!(payload["o"]["name"], "syno-photo-frame");
        assert_eq!(
            payload["availability"][0]["topic"],
            "syno-photo-frame/display/availability"
        );
        let components = payload["cmps"].as_object().unwrap();
        for (key, component) in components {
            assert!(component["p"].is_string(), "{key} needs a platform");
            assert_eq!(
                component["unique_id"],
                format!("syno_photo_frame_display_{key}"),
                "{key} needs a unique ID"
            );
        }
    }

    #[test]
    fn motion_is_a_motion_binary_sensor_that_also_goes_unavailable_on_its_own() {
        let mut publisher = publisher(true);

        let payload = discovery(&connect(
            &mut publisher,
            Instant::now(),
            &frame(clear(), true),
            &diagnostics(None),
        ));

        let motion = &payload["cmps"]["motion"];
        assert_eq!(motion["p"], "binary_sensor");
        assert_eq!(motion["device_class"], "motion");
        assert_eq!(motion["availability_mode"], "all");
        assert_eq!(
            motion["availability"][1]["topic"],
            "syno-photo-frame/display/motion/availability"
        );
    }

    #[test]
    fn without_a_motion_sensor_there_is_no_motion_entity() {
        let mut publisher = publisher(false);

        let messages = connect(
            &mut publisher,
            Instant::now(),
            &frame(None, true),
            &diagnostics(None),
        );

        assert!(discovery(&messages)["cmps"].get("motion").is_none());
        assert!(
            messages
                .iter()
                .all(|message| !message.topic.contains("motion"))
        );
    }

    #[test]
    fn diagnostic_sensors_are_durations_and_counts_in_the_diagnostic_category() {
        let mut publisher = publisher(false);

        let payload = discovery(&connect(
            &mut publisher,
            Instant::now(),
            &frame(None, true),
            &diagnostics(None),
        ));

        let album_age = &payload["cmps"]["album_age"];
        assert_eq!(album_age["device_class"], "duration");
        assert_eq!(album_age["unit_of_measurement"], "s");
        assert_eq!(album_age["entity_category"], "diagnostic");
        assert_eq!(album_age["value_template"], "{{ value_json.album_age }}");
        assert_eq!(payload["cmps"]["stalled"]["device_class"], "problem");
    }

    #[test]
    fn home_assistant_coming_online_republishes_everything_after_the_delay() {
        let mut publisher = publisher(true);
        let start = Instant::now();
        let (frame, diagnostics) = (frame(clear(), true), diagnostics(None));
        connect(&mut publisher, start, &frame, &diagnostics);

        publisher.on_home_assistant_online(start, Duration::from_secs(2));

        assert!(
            tick(
                &mut publisher,
                start + Duration::from_secs(1),
                &frame,
                &diagnostics
            )
            .is_empty()
        );
        let messages = tick(
            &mut publisher,
            start + Duration::from_secs(2),
            &frame,
            &diagnostics,
        );
        assert_eq!(messages[0].topic, "homeassistant/device/display/config");
        assert_eq!(
            payload_on(&messages, "syno-photo-frame/display/motion"),
            Some("OFF"),
            "states have to follow the discovery, or the entities start out unknown"
        );
    }

    /* States */

    #[test]
    fn motion_is_published_when_it_changes_and_not_otherwise() {
        let mut publisher = publisher(true);
        let start = Instant::now();
        let diagnostics = diagnostics(None);
        connect(&mut publisher, start, &frame(clear(), true), &diagnostics);

        let unchanged = tick(&mut publisher, start, &frame(clear(), true), &diagnostics);
        let detected = tick(
            &mut publisher,
            start,
            &frame(Some(Motion::Detected), true),
            &diagnostics,
        );

        assert!(unchanged.is_empty());
        assert_eq!(
            detected,
            vec![Message::retained("syno-photo-frame/display/motion", "ON")]
        );
    }

    #[test]
    fn an_unreadable_sensor_makes_motion_unavailable_without_reporting_motion() {
        let mut publisher = publisher(true);
        let start = Instant::now();
        let diagnostics = diagnostics(None);
        connect(&mut publisher, start, &frame(clear(), true), &diagnostics);

        let broken = tick(
            &mut publisher,
            start,
            &frame(Some(Motion::Unreadable), true),
            &diagnostics,
        );
        let mended = tick(&mut publisher, start, &frame(clear(), true), &diagnostics);

        assert_eq!(
            broken,
            vec![Message::retained(
                "syno-photo-frame/display/motion/availability",
                "offline"
            )]
        );
        assert_eq!(
            mended,
            vec![Message::retained(
                "syno-photo-frame/display/motion/availability",
                "online"
            )]
        );
    }

    #[test]
    fn the_display_state_is_published_when_it_changes() {
        let mut publisher = publisher(true);
        let start = Instant::now();
        let diagnostics = diagnostics(None);
        let on = connect(&mut publisher, start, &frame(clear(), true), &diagnostics);

        let off = tick(&mut publisher, start, &frame(clear(), false), &diagnostics);

        assert_eq!(
            payload_on(&on, "syno-photo-frame/display/display"),
            Some("ON")
        );
        assert_eq!(
            off,
            vec![Message::retained("syno-photo-frame/display/display", "OFF")]
        );
    }

    #[test]
    fn a_reconnect_publishes_every_state_again() {
        let mut publisher = publisher(true);
        let start = Instant::now();
        let (frame, diagnostics) = (frame(clear(), true), diagnostics(None));
        connect(&mut publisher, start, &frame, &diagnostics);

        let again = connect(&mut publisher, start, &frame, &diagnostics);

        for topic in ["motion", "display", "stalled", "diagnostics"] {
            assert!(
                payload_on(&again, &format!("syno-photo-frame/display/{topic}")).is_some(),
                "{topic} has to be sent again on a new session"
            );
        }
    }

    /* Stall */

    fn stalled_after(
        publisher: &mut Publisher,
        now: Instant,
        frame: &frame_state::Snapshot,
        last_photo_ago: Option<Duration>,
    ) -> bool {
        tick(publisher, now, frame, &diagnostics(last_photo_ago));
        publisher.published.stalled.unwrap()
    }

    #[test]
    fn a_photo_older_than_three_intervals_with_the_display_on_is_a_stall() {
        let mut publisher = publisher(true);
        let start = Instant::now();
        let on = frame(clear(), true);
        connect(&mut publisher, start, &on, &diagnostics(None));
        let later = start + INTERVAL * 4;

        assert!(!stalled_after(
            &mut publisher,
            later,
            &on,
            Some(INTERVAL * 3)
        ));
        assert!(stalled_after(
            &mut publisher,
            later,
            &on,
            Some(INTERVAL * 3 + Duration::from_secs(1))
        ));
    }

    #[test]
    fn there_is_no_stall_before_the_first_photo() {
        let mut publisher = publisher(true);
        let start = Instant::now();
        let on = frame(clear(), true);
        connect(&mut publisher, start, &on, &diagnostics(None));

        assert!(!stalled_after(
            &mut publisher,
            start + INTERVAL * 100,
            &on,
            None
        ));
    }

    #[test]
    fn there_is_no_stall_while_the_display_is_off() {
        let mut publisher = publisher(true);
        let start = Instant::now();
        let off = frame(clear(), false);
        connect(&mut publisher, start, &off, &diagnostics(None));

        assert!(!stalled_after(
            &mut publisher,
            start + INTERVAL * 100,
            &off,
            Some(INTERVAL * 100)
        ));
    }

    #[test]
    fn waking_from_standby_with_an_old_photo_on_screen_is_not_a_stall() {
        let mut publisher = publisher(true);
        let start = Instant::now();
        connect(
            &mut publisher,
            start,
            &frame(clear(), false),
            &diagnostics(None),
        );
        let woke_at = start + INTERVAL * 100;
        let on = frame(Some(Motion::Detected), true);

        assert!(!stalled_after(
            &mut publisher,
            woke_at,
            &on,
            Some(INTERVAL * 100)
        ));
        assert!(
            !stalled_after(
                &mut publisher,
                woke_at + INTERVAL * 3,
                &on,
                Some(INTERVAL * 103)
            ),
            "not until the display has been on for as long as a stall takes"
        );
        assert!(stalled_after(
            &mut publisher,
            woke_at + INTERVAL * 3 + Duration::from_secs(1),
            &on,
            Some(INTERVAL * 103 + Duration::from_secs(1))
        ));
    }

    /* Diagnostics */

    #[test]
    fn diagnostics_are_published_once_a_minute() {
        let mut publisher = publisher(false);
        let start = Instant::now();
        let (frame, diagnostics) = (frame(None, true), diagnostics(None));
        let topic = "syno-photo-frame/display/diagnostics";
        let first = connect(&mut publisher, start, &frame, &diagnostics);

        let too_soon = tick(
            &mut publisher,
            start + DIAGNOSTICS_INTERVAL - Duration::from_secs(1),
            &frame,
            &diagnostics,
        );
        let due = tick(
            &mut publisher,
            start + DIAGNOSTICS_INTERVAL,
            &frame,
            &diagnostics,
        );

        assert!(payload_on(&first, topic).is_some());
        assert!(payload_on(&too_soon, topic).is_none());
        assert!(payload_on(&due, topic).is_some());
    }

    #[test]
    fn diagnostics_are_ages_and_counts_with_unknowns_as_null() {
        let mut snapshot = diagnostics(Some(Duration::from_secs(12)));
        snapshot.mirror = Some(MirrorReport {
            held: 200,
            rendered: 150,
            listed: Some(209),
            bytes: 1_000_000,
            last_sync_seconds_ago: None,
            ..MirrorReport::default()
        });

        let payload = diagnostics_payload(&snapshot);

        assert_eq!(
            payload,
            json!({
                "last_photo_change": 12,
                "album_age": null,
                "album_photos": 209,
                "mirrored_photos": 200,
                "rendered_photos": 150,
                "mirror_size": 1_000_000,
            })
        );
    }

    #[test]
    fn the_last_will_and_the_goodbye_both_say_offline() {
        let publisher = publisher(true);

        let expected = Message::retained("syno-photo-frame/display/availability", "offline");
        assert_eq!(publisher.last_will(), expected);
        assert_eq!(publisher.on_stopping(), expected);
    }
}
