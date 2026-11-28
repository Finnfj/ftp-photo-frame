//! What the frame publishes to Home Assistant, and when
//!
//! No I/O here: every method takes the moment and the state it should act on and returns the
//! messages to send, so that the whole of what Home Assistant sees can be tested without a broker.
//! The topics and the discovery payload follow Home Assistant's MQTT device discovery
//! (<https://www.home-assistant.io/integrations/mqtt/>), see ADR 0003.

use std::{
    path::PathBuf,
    time::{Duration, Instant},
};

use serde_json::{Value, json};

use crate::{
    diagnostics, frame_state,
    frame_state::{Command, DisplayMode, Setting},
    standby::Motion,
};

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
    /// When set, the payload is this file's contents instead, read only when the message is sent.
    /// Keeps the publisher free of I/O, and a photo out of memory until it is needed.
    pub file: Option<PathBuf>,
    /// Retained, so that Home Assistant gets the last value straight after its own restart
    pub retain: bool,
}

impl Message {
    fn retained(topic: &str, payload: impl Into<Vec<u8>>) -> Self {
        Self {
            topic: topic.to_string(),
            payload: payload.into(),
            file: None,
            retain: true,
        }
    }

    fn retained_file(topic: &str, file: PathBuf) -> Self {
        Self {
            file: Some(file),
            ..Self::retained(topic, Vec::new())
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
    /// Everything of this frame's own is under here
    base: String,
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
            base: base.clone(),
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

    /// Where a control's state is published
    fn state(&self, control: &str) -> String {
        format!("{}/{control}", self.base)
    }

    /// Where Home Assistant sends a control's commands
    fn command(&self, control: &str) -> String {
        format!("{}/{control}/set", self.base)
    }
}

const DISPLAY_MODE: &str = "display_mode";
const PAUSED: &str = "paused";
const NEXT_PHOTO: &str = "next_photo";
const PRESS: &str = "PRESS";
const CURRENT_PHOTO: &str = "current_photo";
const CURRENT_PHOTO_IMAGE: &str = "current_photo_image";

/// Home Assistant keeps no more than this many characters of a state
const LONGEST_STATE: usize = 255;

/// A setting's name in topics and in Home Assistant
const fn setting_control(setting: Setting) -> (&'static str, &'static str) {
    match setting {
        Setting::MotionHold => ("motion_hold", "Hold time"),
        Setting::StandbyTimeout => ("standby_timeout", "Standby timeout"),
        Setting::PhotoChangeInterval => ("interval", "Interval"),
    }
}

/// What was last sent, so that states are only published when they change
#[derive(Debug, Default)]
struct Published {
    motion: Option<&'static str>,
    motion_available: Option<bool>,
    display_on: Option<bool>,
    stalled: Option<bool>,
    display_mode: Option<DisplayMode>,
    paused: Option<bool>,
    settings: Option<frame_state::Settings>,
    /// The key of the photo last reported, [None] inside when it was none
    current_photo: Option<Option<String>>,
}

pub struct Publisher {
    device: Device,
    topics: Topics,
    has_motion_sensor: bool,
    /// Whether the photo on screen itself is sent, not only its name. Off unless asked for: every
    /// photo would otherwise end up on the broker's disk and in Home Assistant's history.
    publish_photo: bool,
    published: Published,
    /// The settings the frame was started with
    command_line: frame_state::Settings,
    /// Since when the slideshow has been running, i.e. the display on and not paused, which a
    /// stall is measured against as well: a frame waking from standby or resuming from a pause has
    /// an old photo on screen for a moment, and that is not a stall
    watching_since: Option<Instant>,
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
    /// `command_line` are the settings the frame was started with, which a setting from Home
    /// Assistant is reported against
    pub fn new(
        device: Device,
        discovery_prefix: &str,
        has_motion_sensor: bool,
        publish_photo: bool,
        command_line: frame_state::Settings,
    ) -> Self {
        let topics = Topics::new(discovery_prefix, &device.id);
        Self {
            device,
            topics,
            has_motion_sensor,
            publish_photo,
            published: Published::default(),
            command_line,
            watching_since: None,
            next_diagnostics: Instant::now(),
            republish_at: None,
        }
    }

    /// The topic Home Assistant announces itself on, which the frame subscribes to
    pub fn home_assistant_status_topic(&self) -> &str {
        &self.topics.home_assistant_status
    }

    /// The topics Home Assistant sends commands on, as one subscription
    pub fn command_topic_filter(&self) -> String {
        self.topics.command("+")
    }

    /// Turns a command from Home Assistant into one for the frame, or [None] for anything that
    /// makes no sense. `retained` is true for a command the broker kept from before the frame
    /// started, which is how a setting made in Home Assistant survives a restart.
    pub fn on_command(&mut self, topic: &str, payload: &[u8], retained: bool) -> Option<Command> {
        let control = topic
            .strip_prefix(self.topics.base.as_str())
            .and_then(|rest| rest.strip_prefix('/'))
            .and_then(|rest| rest.strip_suffix("/set"))?;
        let payload = String::from_utf8_lossy(payload);
        let payload = payload.trim();

        if let Some(setting) = self
            .settings_offered()
            .find(|setting| setting_control(*setting).0 == control)
        {
            let Some(value) = seconds(payload, setting) else {
                log::warn!("Ignoring {payload:?} for {control}: not a whole number in range");
                return None;
            };
            let name = setting_control(setting).1;
            let command_line = self.command_line.get(setting).as_secs();
            if retained {
                log::info!(
                    "{name} is {} s as set in Home Assistant; {} {command_line} s does not apply",
                    value.as_secs(),
                    setting.option(),
                );
            } else {
                log::info!("{name} set to {} s from Home Assistant", value.as_secs());
            }
            return Some(Command::Set(setting, value));
        }

        let command = match control {
            DISPLAY_MODE => DisplayMode::from_name(payload).map(Command::SetDisplayMode),
            PAUSED => match payload {
                ON => Some(Command::SetPaused(true)),
                OFF => Some(Command::SetPaused(false)),
                _ => None,
            },
            NEXT_PHOTO => (payload == PRESS).then_some(Command::NextPhoto),
            _ => None,
        };
        match command {
            None => log::warn!("Ignoring {payload:?} for {control}"),
            /* Kept by the broker from some earlier session. The display mode and the pause start
             * afresh with every run, so that a frame left dark by a forgotten "off" is not dark
             * again after a restart. */
            Some(_) if retained => {
                log::info!("Ignoring a kept {payload:?} for {control}: it starts afresh every run");
                return None;
            }
            Some(command) => log::info!("{command:?} from Home Assistant"),
        }
        command
    }

    /// The settings Home Assistant may change. The motion sensor's only with a motion sensor.
    fn settings_offered(&self) -> impl Iterator<Item = Setting> + '_ {
        Setting::ALL
            .into_iter()
            .filter(|setting| self.has_motion_sensor || *setting == Setting::PhotoChangeInterval)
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
        if !self.publish_photo {
            /* An empty retained message deletes the stored one (MQTT 3.1.1, 3.3.1.3), so a photo
             * kept from when publishing was on does not stay on the broker's disk */
            messages.push(Message::retained(
                &self.topics.state(CURRENT_PHOTO_IMAGE),
                Vec::new(),
            ));
        }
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

        if frame.display_on && !frame.paused {
            self.watching_since.get_or_insert(now);
        } else {
            self.watching_since = None;
        }
        if self.published.display_on != Some(frame.display_on) {
            self.published.display_on = Some(frame.display_on);
            messages.push(Message::retained(
                &self.topics.display,
                on_off(frame.display_on),
            ));
        }

        if self.published.display_mode != Some(frame.display_mode) {
            self.published.display_mode = Some(frame.display_mode);
            messages.push(Message::retained(
                &self.topics.state(DISPLAY_MODE),
                frame.display_mode.name(),
            ));
        }
        if self.published.paused != Some(frame.paused) {
            self.published.paused = Some(frame.paused);
            messages.push(Message::retained(
                &self.topics.state(PAUSED),
                on_off(frame.paused),
            ));
        }
        let before = self.published.settings.replace(frame.settings);
        for setting in self.settings_offered() {
            let value = frame.settings.get(setting);
            if before.map(|before| before.get(setting)) != Some(value) {
                messages.push(Message::retained(
                    &self.topics.state(setting_control(setting).0),
                    value.as_secs().to_string(),
                ));
            }
        }

        let current_key = frame.current_photo.as_ref().map(|photo| photo.key.clone());
        if self.published.current_photo.as_ref() != Some(&current_key) {
            self.published.current_photo = Some(current_key);
            messages.push(Message::retained(
                &self.topics.state(CURRENT_PHOTO),
                current_photo_payload(frame.current_photo.as_ref()).to_string(),
            ));
            /* Only what somebody could be looking at, and only a file small enough to send */
            if self.publish_photo
                && frame.display_on
                && let Some(file) = frame
                    .current_photo
                    .as_ref()
                    .and_then(|photo| photo.file.clone())
            {
                messages.push(Message::retained_file(
                    &self.topics.state(CURRENT_PHOTO_IMAGE),
                    file,
                ));
            }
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
    /// is off or the slideshow paused, and not before the first photo, which on a fresh album can
    /// take minutes.
    fn is_stalled(&self, now: Instant, reading: &Reading) -> bool {
        let limit = reading.frame.settings.photo_change_interval * STALL_INTERVALS;
        let Some(last_photo) = &reading.diagnostics.last_photo_shown else {
            return false;
        };
        let Some(watching_since) = self.watching_since else {
            return false;
        };
        last_photo.ago > limit && now.saturating_duration_since(watching_since) > limit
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
        components[CURRENT_PHOTO] = json!({
            "p": "sensor",
            "name": "Current photo",
            "unique_id": unique_id(CURRENT_PHOTO),
            "icon": "mdi:image",
            "state_topic": self.topics.state(CURRENT_PHOTO),
            "value_template": "{{ value_json.name }}",
            "json_attributes_topic": self.topics.state(CURRENT_PHOTO),
            "json_attributes_template": "{{ {'path': value_json.path} | tojson }}",
        });
        components[CURRENT_PHOTO_IMAGE] = if self.publish_photo {
            json!({
                "p": "image",
                "name": "Current photo",
                "unique_id": unique_id(CURRENT_PHOTO_IMAGE),
                "image_topic": self.topics.state(CURRENT_PHOTO_IMAGE),
                "content_type": "image/jpeg",
            })
        } else {
            /* The platform alone removes a component that an earlier run announced */
            json!({ "p": "image" })
        };
        components[DISPLAY_MODE] = json!({
            "p": "select",
            "name": "Display mode",
            "unique_id": unique_id(DISPLAY_MODE),
            "options": DisplayMode::ALL.map(DisplayMode::name),
            "command_topic": self.topics.command(DISPLAY_MODE),
            "state_topic": self.topics.state(DISPLAY_MODE),
        });
        components[PAUSED] = json!({
            "p": "switch",
            "name": "Paused",
            "unique_id": unique_id(PAUSED),
            "command_topic": self.topics.command(PAUSED),
            "state_topic": self.topics.state(PAUSED),
        });
        components[NEXT_PHOTO] = json!({
            "p": "button",
            "name": "Next photo",
            "unique_id": unique_id(NEXT_PHOTO),
            "command_topic": self.topics.command(NEXT_PHOTO),
        });
        for setting in self.settings_offered() {
            let (control, name) = setting_control(setting);
            let range = setting.seconds();
            components[control] = json!({
                "p": "number",
                "name": name,
                "unique_id": unique_id(control),
                "command_topic": self.topics.command(control),
                "state_topic": self.topics.state(control),
                "min": range.start(),
                "max": range.end(),
                "step": 1,
                "mode": "box",
                "unit_of_measurement": "s",
                "device_class": "duration",
                "entity_category": "config",
                /* Kept by the broker, so that a value set in Home Assistant is replayed to the
                 * frame when it starts, and wins over the command line */
                "retain": true,
            });
        }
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

/// The photo on screen: its file name as the state, cut to what Home Assistant keeps, and the whole
/// key as an attribute. `null` while there is none, which Home Assistant shows as unknown.
fn current_photo_payload(photo: Option<&frame_state::CurrentPhoto>) -> Value {
    let Some(photo) = photo else {
        return json!({ "name": null, "path": null });
    };
    let name = photo.key.rsplit('/').next().unwrap_or(&photo.key);
    json!({
        "name": name.chars().take(LONGEST_STATE).collect::<String>(),
        "path": photo.key,
    })
}

/// A setting from Home Assistant: a whole number of seconds in the setting's range. Home Assistant
/// may send "60.0" for 60.
fn seconds(payload: &str, setting: Setting) -> Option<Duration> {
    let value: f64 = payload.parse().ok()?;
    if !value.is_finite() || value.fract() != 0.0 || value < 0.0 {
        return None;
    }
    let seconds = value as u64;
    setting
        .seconds()
        .contains(&seconds)
        .then(|| Duration::from_secs(seconds))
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
        frame_state::{Command, CurrentPhoto, DisplayMode, Setting, Settings},
    };

    const INTERVAL: Duration = Duration::from_secs(30);

    const SETTINGS: Settings = Settings {
        motion_hold: Duration::ZERO,
        standby_timeout: Duration::from_secs(300),
        photo_change_interval: INTERVAL,
    };

    fn device() -> Device {
        Device {
            id: "display".to_string(),
            name: "Photo frame (display)".to_string(),
            version: "1.2.3".to_string(),
        }
    }

    fn publisher(has_motion_sensor: bool) -> Publisher {
        Publisher::new(
            device(),
            "homeassistant",
            has_motion_sensor,
            false,
            SETTINGS,
        )
    }

    fn frame(motion: Option<Motion>, display_on: bool) -> frame_state::Snapshot {
        frame_state::Snapshot {
            motion,
            display_on,
            display_mode: DisplayMode::Automatic,
            paused: false,
            settings: SETTINGS,
            current_photo: None,
        }
    }

    fn paused(mut frame: frame_state::Snapshot) -> frame_state::Snapshot {
        frame.paused = true;
        frame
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
            frame: None,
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
            if component.as_object().unwrap().len() == 1 {
                /* The platform alone is how a component is removed */
                continue;
            }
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

    /* Controls */

    fn connected(has_motion_sensor: bool) -> (Publisher, Vec<Message>) {
        let mut publisher = publisher(has_motion_sensor);
        let motion = has_motion_sensor.then(clear).flatten();
        let messages = connect(
            &mut publisher,
            Instant::now(),
            &frame(motion, true),
            &diagnostics(None),
        );
        (publisher, messages)
    }

    #[test]
    fn the_controls_are_announced() {
        let (_, messages) = connected(true);
        let components = &discovery(&messages)["cmps"];

        let display_mode = &components["display_mode"];
        assert_eq!(display_mode["p"], "select");
        assert_eq!(display_mode["options"], json!(["Automatic", "On", "Off"]));
        assert_eq!(
            display_mode["command_topic"],
            "syno-photo-frame/display/display_mode/set"
        );
        assert_eq!(components["paused"]["p"], "switch");
        assert_eq!(components["next_photo"]["p"], "button");
        assert_eq!(
            components["next_photo"]["command_topic"],
            "syno-photo-frame/display/next_photo/set"
        );
    }

    #[test]
    fn the_settings_are_numbers_kept_on_the_broker_within_their_ranges() {
        let (_, messages) = connected(true);
        let components = &discovery(&messages)["cmps"];

        let interval = &components["interval"];
        assert_eq!(interval["p"], "number");
        assert_eq!(interval["min"], 5);
        assert_eq!(interval["max"], 3600);
        assert_eq!(interval["unit_of_measurement"], "s");
        assert_eq!(interval["entity_category"], "config");
        assert_eq!(
            interval["retain"], true,
            "a value set in Home Assistant has to survive the frame's restart"
        );
        assert_eq!(components["motion_hold"]["min"], 0);
        assert_eq!(components["motion_hold"]["max"], 600);
        assert_eq!(components["standby_timeout"]["max"], 3600);
    }

    #[test]
    fn without_a_motion_sensor_only_the_interval_is_a_setting() {
        let (_, messages) = connected(false);
        let components = &discovery(&messages)["cmps"];

        assert!(components.get("interval").is_some());
        assert!(components.get("motion_hold").is_none());
        assert!(components.get("standby_timeout").is_none());
        assert!(
            components.get("display_mode").is_some(),
            "the display can still be switched"
        );
    }

    #[test]
    fn the_controls_report_their_state() {
        let (_, messages) = connected(true);

        assert_eq!(
            payload_on(&messages, "syno-photo-frame/display/display_mode"),
            Some("Automatic")
        );
        assert_eq!(
            payload_on(&messages, "syno-photo-frame/display/paused"),
            Some("OFF")
        );
        assert_eq!(
            payload_on(&messages, "syno-photo-frame/display/interval"),
            Some("30")
        );
        assert_eq!(
            payload_on(&messages, "syno-photo-frame/display/standby_timeout"),
            Some("300")
        );
        assert_eq!(
            payload_on(&messages, "syno-photo-frame/display/motion_hold"),
            Some("0")
        );
    }

    #[test]
    fn a_changed_control_is_published_when_it_changes() {
        let (mut publisher, _) = connected(true);
        let mut changed = frame(clear(), true);
        changed.display_mode = DisplayMode::Off;
        changed.settings.photo_change_interval = Duration::from_secs(60);

        let messages = tick(&mut publisher, Instant::now(), &changed, &diagnostics(None));

        assert_eq!(
            payload_on(&messages, "syno-photo-frame/display/display_mode"),
            Some("Off")
        );
        assert_eq!(
            payload_on(&messages, "syno-photo-frame/display/interval"),
            Some("60")
        );
        assert!(payload_on(&messages, "syno-photo-frame/display/paused").is_none());
    }

    #[test]
    fn commands_are_listened_for_under_the_frame_s_own_topics() {
        let (publisher, _) = connected(true);

        assert_eq!(
            publisher.command_topic_filter(),
            "syno-photo-frame/display/+/set"
        );
    }

    fn command(publisher: &mut Publisher, control: &str, payload: &str) -> Option<Command> {
        publisher.on_command(
            &format!("syno-photo-frame/display/{control}/set"),
            payload.as_bytes(),
            false,
        )
    }

    #[test]
    fn commands_from_home_assistant_become_commands_to_the_frame() {
        let (mut publisher, _) = connected(true);

        assert_eq!(
            command(&mut publisher, "display_mode", "Off"),
            Some(Command::SetDisplayMode(DisplayMode::Off))
        );
        assert_eq!(
            command(&mut publisher, "paused", "ON"),
            Some(Command::SetPaused(true))
        );
        assert_eq!(
            command(&mut publisher, "paused", "OFF"),
            Some(Command::SetPaused(false))
        );
        assert_eq!(
            command(&mut publisher, "next_photo", "PRESS"),
            Some(Command::NextPhoto)
        );
        assert_eq!(
            command(&mut publisher, "interval", "60"),
            Some(Command::Set(
                Setting::PhotoChangeInterval,
                Duration::from_secs(60)
            ))
        );
        assert_eq!(
            command(&mut publisher, "motion_hold", "45.0"),
            Some(Command::Set(Setting::MotionHold, Duration::from_secs(45))),
            "Home Assistant may send a whole number with a decimal point"
        );
    }

    #[test]
    fn commands_that_make_no_sense_are_ignored() {
        let (mut publisher, _) = connected(true);

        for (control, payload) in [
            ("display_mode", "off"),
            ("paused", "yes"),
            ("next_photo", "PUSH"),
            ("interval", "4"),
            ("interval", "3601"),
            ("interval", "12.5"),
            ("interval", "soon"),
            ("standby_timeout", "-10"),
            ("brightness", "50"),
        ] {
            assert_eq!(
                command(&mut publisher, control, payload),
                None,
                "{control} {payload} must be ignored"
            );
        }
    }

    #[test]
    fn without_a_motion_sensor_its_settings_are_not_taken() {
        let (mut publisher, _) = connected(false);

        assert_eq!(command(&mut publisher, "motion_hold", "30"), None);
        assert_eq!(command(&mut publisher, "standby_timeout", "60"), None);
    }

    #[test]
    fn there_is_no_stall_while_paused() {
        let mut publisher = publisher(true);
        let start = Instant::now();
        let on = paused(frame(clear(), true));
        connect(&mut publisher, start, &on, &diagnostics(None));

        assert!(!stalled_after(
            &mut publisher,
            start + INTERVAL * 100,
            &on,
            Some(INTERVAL * 100)
        ));
    }

    #[test]
    fn resuming_with_an_old_photo_on_screen_is_not_a_stall() {
        let mut publisher = publisher(true);
        let start = Instant::now();
        connect(
            &mut publisher,
            start,
            &paused(frame(clear(), true)),
            &diagnostics(None),
        );
        let resumed_at = start + INTERVAL * 100;
        let on = frame(clear(), true);

        assert!(!stalled_after(
            &mut publisher,
            resumed_at,
            &on,
            Some(INTERVAL * 100)
        ));
        assert!(stalled_after(
            &mut publisher,
            resumed_at + INTERVAL * 3 + Duration::from_secs(1),
            &on,
            Some(INTERVAL * 103 + Duration::from_secs(1))
        ));
    }

    /* The photo on screen */

    fn showing(
        mut frame: frame_state::Snapshot,
        key: &str,
        file: Option<&str>,
    ) -> frame_state::Snapshot {
        frame.current_photo = Some(CurrentPhoto {
            key: key.to_string(),
            file: file.map(PathBuf::from),
        });
        frame
    }

    fn photo_publisher() -> Publisher {
        Publisher::new(device(), "homeassistant", true, true, SETTINGS)
    }

    const NAME_TOPIC: &str = "syno-photo-frame/display/current_photo";
    const IMAGE_TOPIC: &str = "syno-photo-frame/display/current_photo_image";

    fn images(messages: &[Message]) -> Vec<&Message> {
        messages
            .iter()
            .filter(|message| message.topic == IMAGE_TOPIC && message.file.is_some())
            .collect()
    }

    #[test]
    fn the_photo_on_screen_is_named_by_its_file_with_the_whole_path_beside_it() {
        let (mut publisher, connected) = connected(true);
        let messages = tick(
            &mut publisher,
            Instant::now(),
            &showing(frame(clear(), true), "/Photos/holiday/beach.jpg", None),
            &diagnostics(None),
        );

        assert_eq!(
            serde_json::from_str::<Value>(payload_on(&connected, NAME_TOPIC).unwrap()).unwrap(),
            json!({ "name": null, "path": null }),
            "before the first photo there is none, which Home Assistant shows as unknown"
        );
        assert_eq!(
            serde_json::from_str::<Value>(payload_on(&messages, NAME_TOPIC).unwrap()).unwrap(),
            json!({ "name": "beach.jpg", "path": "/Photos/holiday/beach.jpg" })
        );
    }

    #[test]
    fn a_name_too_long_for_a_state_is_cut_to_what_home_assistant_keeps() {
        let long = "x".repeat(300);
        let payload = current_photo_payload(Some(&CurrentPhoto {
            key: format!("/Photos/{long}"),
            file: None,
        }));

        assert_eq!(payload["name"].as_str().unwrap().chars().count(), 255);
        assert_eq!(payload["path"], format!("/Photos/{long}"));
    }

    #[test]
    fn the_name_is_published_only_when_the_photo_changes() {
        let (mut publisher, _) = connected(true);
        let now = Instant::now();
        let a = showing(frame(clear(), true), "a.jpg", None);
        tick(&mut publisher, now, &a, &diagnostics(None));

        let again = tick(&mut publisher, now, &a, &diagnostics(None));

        assert!(payload_on(&again, NAME_TOPIC).is_none());
    }

    #[test]
    fn with_photo_publishing_on_the_photo_is_sent_from_its_file() {
        let mut publisher = photo_publisher();
        let now = Instant::now();
        connect(
            &mut publisher,
            now,
            &frame(clear(), true),
            &diagnostics(None),
        );

        let messages = tick(
            &mut publisher,
            now,
            &showing(frame(clear(), true), "a.jpg", Some("/album/renders/a.jpg")),
            &diagnostics(None),
        );

        assert_eq!(
            images(&messages),
            vec![&Message::retained_file(
                IMAGE_TOPIC,
                PathBuf::from("/album/renders/a.jpg")
            )]
        );
    }

    #[test]
    fn no_photo_is_sent_while_the_display_is_off() {
        let mut publisher = photo_publisher();
        let now = Instant::now();
        connect(
            &mut publisher,
            now,
            &frame(clear(), false),
            &diagnostics(None),
        );

        let messages = tick(
            &mut publisher,
            now,
            &showing(frame(clear(), false), "a.jpg", Some("/album/renders/a.jpg")),
            &diagnostics(None),
        );

        assert!(images(&messages).is_empty());
        assert!(
            payload_on(&messages, NAME_TOPIC).is_some(),
            "the name costs nothing and is still sent"
        );
    }

    #[test]
    fn a_photo_with_no_file_small_enough_is_named_but_not_sent() {
        let mut publisher = photo_publisher();
        let now = Instant::now();
        connect(
            &mut publisher,
            now,
            &frame(clear(), true),
            &diagnostics(None),
        );

        let messages = tick(
            &mut publisher,
            now,
            &showing(frame(clear(), true), "huge.jpg", None),
            &diagnostics(None),
        );

        assert!(images(&messages).is_empty());
        assert!(payload_on(&messages, NAME_TOPIC).is_some());
    }

    #[test]
    fn a_reconnect_sends_the_photo_again() {
        let mut publisher = photo_publisher();
        let now = Instant::now();
        let on_screen = showing(frame(clear(), true), "a.jpg", Some("/album/renders/a.jpg"));
        connect(&mut publisher, now, &on_screen, &diagnostics(None));

        let again = connect(&mut publisher, now, &on_screen, &diagnostics(None));

        assert_eq!(images(&again).len(), 1);
    }

    #[test]
    fn with_photo_publishing_on_the_image_entity_is_announced() {
        let mut publisher = photo_publisher();
        let payload = discovery(&connect(
            &mut publisher,
            Instant::now(),
            &frame(clear(), true),
            &diagnostics(None),
        ));

        let image = &payload["cmps"]["current_photo_image"];
        assert_eq!(image["p"], "image");
        assert_eq!(image["image_topic"], IMAGE_TOPIC);
        assert_eq!(image["content_type"], "image/jpeg");
        assert_eq!(payload["cmps"]["current_photo"]["p"], "sensor");
    }

    #[test]
    fn with_photo_publishing_off_the_image_entity_and_any_kept_photo_are_removed() {
        let (_, messages) = connected(true);

        assert_eq!(
            discovery(&messages)["cmps"]["current_photo_image"],
            json!({ "p": "image" })
        );
        let clearing = messages
            .iter()
            .find(|message| message.topic == IMAGE_TOPIC)
            .expect("the kept photo has to be cleared");
        assert!(clearing.payload.is_empty() && clearing.retain && clearing.file.is_none());
    }
}
