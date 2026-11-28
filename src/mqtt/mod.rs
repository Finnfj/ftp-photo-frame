//! Publishing the frame to Home Assistant over MQTT, see ADR 0003
//!
//! Two threads. `mqtt` drives the connection -- rumqttc only makes progress while somebody keeps
//! asking it for the next event -- and turns what arrives into a few [Control] messages.
//! `mqtt-publish` decides what to send: it reads the [FrameState] and the [Diagnostics] a few times
//! a second and hands the [Publisher]'s messages to the client without ever waiting on it. A broker
//! that is down, slow or gone therefore costs the slideshow nothing. Commands from Home Assistant
//! take the same way in reverse, and reach the slideshow loop as [Command]s.

mod publisher;

use std::{
    sync::{
        Arc,
        mpsc::{self, RecvTimeoutError},
    },
    thread,
    time::{Duration, Instant, SystemTime},
};

use anyhow::{Result, bail};
use rumqttc::{Client, Event, LastWill, MqttOptions, Outgoing, Packet, QoS};

use crate::{
    diagnostics::{Diagnostics, MQTT},
    frame_state::{Command, FrameState},
    http::Url,
};

pub use publisher::Device;
use publisher::{Message, Publisher, Reading};

/// The environment variable the broker password is read from. Never a command line option: those
/// are visible to every user of the machine in the process list.
pub const PASSWORD_VARIABLE: &str = "SYNO_PHOTO_FRAME_MQTT_PASSWORD";

pub const DEFAULT_PORT: u16 = 1883;

/// How often the frame's state is looked at for changes. Motion has already been debounced by
/// then, so this only adds latency, and a quarter of a second is not noticeable in an automation.
const TICK: Duration = Duration::from_millis(250);

/// The broker declares the frame gone after one and a half keep-alives without a word from it
/// (MQTT 3.1.1, 3.1.2.10), so this decides how soon Home Assistant shows it unavailable
const KEEP_ALIVE: Duration = Duration::from_secs(30);

const FIRST_RETRY: Duration = Duration::from_secs(1);
const LONGEST_RETRY: Duration = Duration::from_secs(60);

/// How long a clean exit waits for "offline" to reach the broker before giving up on it
const GOODBYE_TIMEOUT: Duration = Duration::from_secs(2);

/// Room for a whole round of discovery and states, so that a full republish does not find the
/// client's queue full
const REQUEST_CAPACITY: usize = 32;

/// The largest photo sent to Home Assistant. A screen-sized rendering is well under a megabyte;
/// this is the limit for an original that turned out bigger than expected.
const LONGEST_PHOTO: usize = 4 * 1024 * 1024;

/// What the frame accepts from the broker: commands and Home Assistant's status, all tiny.
/// rumqttc's own default.
const LONGEST_INCOMING: usize = 10 * 1024;

pub struct Config {
    pub host: String,
    pub port: u16,
    pub user: Option<String>,
    pub password: Option<String>,
    pub discovery_prefix: String,
    pub device: Device,
    pub has_motion_sensor: bool,
    pub publish_photo: bool,
}

/// What the connection thread tells the publishing thread
enum Control {
    Connected,
    HomeAssistantOnline,
    /// A message on one of the frame's command topics
    Command {
        topic: String,
        payload: Vec<u8>,
        retained: bool,
    },
    Stop,
}

/// Keeps the integration running. Dropping it says goodbye: the frame announces itself offline
/// rather than leaving Home Assistant to find out from the broker a minute later.
pub struct Mqtt {
    control: mpsc::Sender<Control>,
    gone: mpsc::Receiver<()>,
}

impl Drop for Mqtt {
    fn drop(&mut self) {
        if self.control.send(Control::Stop).is_ok() {
            /* Bounded: with the broker unreachable the goodbye never leaves, and an exit must not
             * hang on it */
            let _ = self.gone.recv_timeout(GOODBYE_TIMEOUT);
        }
    }
}

pub fn start(
    config: Config,
    frame_state: Arc<FrameState>,
    diagnostics: Arc<Diagnostics>,
    commands: mpsc::Sender<Command>,
) -> Result<Mqtt> {
    /* Read before any command can have changed them, so these are the command line's values */
    let publisher = Publisher::new(
        config.device.clone(),
        &config.discovery_prefix,
        config.has_motion_sensor,
        config.publish_photo,
        frame_state.snapshot().settings,
    );

    let mut options = MqttOptions::new(
        format!("syno-photo-frame-{}", config.device.id),
        &config.host,
        config.port,
    );
    options.set_keep_alive(KEEP_ALIVE);
    /* Room for a photo on the way out; the rest of the protocol stays far below this */
    options.set_max_packet_size(LONGEST_INCOMING, LONGEST_PHOTO + 1024);
    let will = publisher.last_will();
    options.set_last_will(LastWill::new(
        will.topic,
        will.payload,
        QoS::AtLeastOnce,
        will.retain,
    ));
    match (&config.user, &config.password) {
        (Some(user), password) => {
            options.set_credentials(user, password.clone().unwrap_or_default());
        }
        (None, Some(_)) => {
            log::warn!("{PASSWORD_VARIABLE} is set but --mqtt-user is not, so it is not used")
        }
        (None, None) => (),
    }
    let (client, mut connection) = Client::new(options, REQUEST_CAPACITY);

    let (control_sender, control_receiver) = mpsc::channel();
    let (gone_sender, gone_receiver) = mpsc::channel();
    let home_assistant_status = publisher.home_assistant_status_topic().to_string();
    let broker = format!("{}:{}", config.host, config.port);

    let connection_control = control_sender.clone();
    let connection_diagnostics = Arc::clone(&diagnostics);
    thread::Builder::new()
        .name("mqtt".to_string())
        .spawn(move || {
            connection_diagnostics.doing(MQTT, format!("connecting to the broker at {broker}"));
            let mut retry = FIRST_RETRY;
            for event in connection.iter() {
                match event {
                    Ok(Event::Incoming(Packet::ConnAck(_))) => {
                        log::info!("Connected to the MQTT broker at {broker}");
                        connection_diagnostics.doing(MQTT, format!("connected to {broker}"));
                        retry = FIRST_RETRY;
                        let _ = connection_control.send(Control::Connected);
                    }
                    Ok(Event::Incoming(Packet::Publish(publish)))
                        if publish.topic == home_assistant_status
                            && publish.payload.as_ref() == b"online" =>
                    {
                        let _ = connection_control.send(Control::HomeAssistantOnline);
                    }
                    Ok(Event::Incoming(Packet::Publish(publish)))
                        if publish.topic != home_assistant_status =>
                    {
                        let _ = connection_control.send(Control::Command {
                            topic: publish.topic,
                            payload: publish.payload.to_vec(),
                            retained: publish.retain,
                        });
                    }
                    Ok(Event::Outgoing(Outgoing::Disconnect)) => {
                        let _ = gone_sender.send(());
                        return;
                    }
                    Ok(_) => (),
                    Err(error) => {
                        /* rumqttc reconnects on the very next poll, which on a frame whose Wi-Fi
                         * is down would be a busy loop, so the waiting is done here */
                        log::warn!(
                            "MQTT broker at {broker}: {error}; retrying in {} s",
                            retry.as_secs()
                        );
                        connection_diagnostics.doing(
                            MQTT,
                            format!("waiting to reconnect to {broker} after: {error}"),
                        );
                        thread::sleep(retry);
                        retry = (retry * 2).min(LONGEST_RETRY);
                    }
                }
            }
        })?;

    thread::Builder::new()
        .name("mqtt-publish".to_string())
        .spawn(move || {
            publish_loop(
                publisher,
                &client,
                &control_receiver,
                &frame_state,
                &diagnostics,
                &commands,
            )
        })?;

    Ok(Mqtt {
        control: control_sender,
        gone: gone_receiver,
    })
}

fn publish_loop(
    mut publisher: Publisher,
    client: &Client,
    control: &mpsc::Receiver<Control>,
    frame_state: &FrameState,
    diagnostics: &Diagnostics,
    commands: &mpsc::Sender<Command>,
) {
    let read = || (frame_state.snapshot(), diagnostics.snapshot());
    loop {
        let messages = match control.recv_timeout(TICK) {
            Ok(Control::Connected) => {
                /* Again on every connect: the session is a clean one, so the broker has forgotten
                 * any earlier subscription. Retained commands -- settings made in Home Assistant
                 * -- arrive straight after. */
                for topic in [
                    publisher.home_assistant_status_topic().to_string(),
                    publisher.command_topic_filter(),
                ] {
                    if let Err(error) = client.try_subscribe(&topic, QoS::AtLeastOnce) {
                        log::warn!("Cannot subscribe to {topic}: {error}");
                    }
                }
                let (frame, diagnostics) = read();
                publisher.on_connected(
                    Instant::now(),
                    &Reading {
                        frame: &frame,
                        diagnostics: &diagnostics,
                    },
                )
            }
            Ok(Control::HomeAssistantOnline) => {
                publisher.on_home_assistant_online(Instant::now(), republish_delay());
                continue;
            }
            Ok(Control::Command {
                topic,
                payload,
                retained,
            }) => {
                if let Some(command) = publisher.on_command(&topic, &payload, retained) {
                    let _ = commands.send(command);
                }
                continue;
            }
            Ok(Control::Stop) | Err(RecvTimeoutError::Disconnected) => {
                send(client, publisher.on_stopping());
                let _ = client.try_disconnect();
                return;
            }
            Err(RecvTimeoutError::Timeout) => {
                let (frame, diagnostics) = read();
                publisher.on_tick(
                    Instant::now(),
                    &Reading {
                        frame: &frame,
                        diagnostics: &diagnostics,
                    },
                )
            }
        };
        for message in messages {
            send(client, message);
        }
    }
}

/// Never waits: a full queue means the broker is away, and everything is sent again on reconnect
fn send(client: &Client, message: Message) {
    let payload = match &message.file {
        None => message.payload,
        Some(file) => match photo_payload(file) {
            Ok(bytes) => bytes,
            Err(error) => {
                log::warn!("Not sending {} to Home Assistant: {error}", file.display());
                return;
            }
        },
    };
    if let Err(error) = client.try_publish(message.topic, QoS::AtLeastOnce, message.retain, payload)
    {
        log::debug!("MQTT message dropped: {error}");
    }
}

/// A photo file's contents, if it is something Home Assistant's image entity can show as
/// announced: a JPEG, of a size worth sending
fn photo_payload(file: &std::path::Path) -> Result<Vec<u8>> {
    let length = std::fs::metadata(file)?.len();
    if length > LONGEST_PHOTO as u64 {
        bail!("it is {length} bytes, more than the {LONGEST_PHOTO} sent at most")
    }
    let bytes = std::fs::read(file)?;
    /* The image entity is announced as image/jpeg; a PNG original small enough to need no
     * rendering would be shown as a broken image */
    if !bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        bail!("it is not a JPEG")
    }
    Ok(bytes)
}

/// Between one and five seconds, as Home Assistant recommends a random delay before answering its
/// birth message. Not worth a random number generator: the sub-second clock is random enough here.
fn republish_delay() -> Duration {
    let nanos = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |since| since.subsec_nanos());
    Duration::from_millis(1000 + u64::from(nanos % 4000))
}

/// Checks a `--mqtt-broker` address: `mqtt://host[:port]`, and nothing else
pub fn parse_broker(url: &Url) -> Result<(String, u16)> {
    if url.scheme() != "mqtt" {
        bail!("must start with mqtt:// (TLS is not supported)")
    }
    if !url.username().is_empty() || url.password().is_some() {
        bail!(
            "must not contain a user or password; use --mqtt-user and the {PASSWORD_VARIABLE} \
             environment variable"
        )
    }
    if !matches!(url.path(), "" | "/") || url.query().is_some() || url.fragment().is_some() {
        bail!("must be just mqtt://host or mqtt://host:port")
    }
    let Some(host) = url.host_str().filter(|host| !host.is_empty()) else {
        bail!("must name a host")
    };
    Ok((host.to_string(), url.port().unwrap_or(DEFAULT_PORT)))
}

/// The device ID to use when `--mqtt-device-id` is not given: the machine's host name, cut down to
/// what topics and Home Assistant's object IDs allow
pub fn default_device_id() -> String {
    let hostname = std::fs::read_to_string("/etc/hostname").unwrap_or_default();
    let id = sanitize_device_id(hostname.trim());
    if id.is_empty() {
        "photo-frame".to_string()
    } else {
        id
    }
}

/// Keeps `[a-z0-9_-]` and replaces everything else with `_`, lower-casing on the way
pub fn sanitize_device_id(raw: &str) -> String {
    raw.chars()
        .map(|c| match c.to_ascii_lowercase() {
            c @ ('a'..='z' | '0'..='9' | '_' | '-') => c,
            _ => '_',
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn broker(url: &str) -> Result<(String, u16)> {
        parse_broker(&Url::parse(url).unwrap())
    }

    #[test]
    fn a_broker_address_gives_host_and_port() {
        assert_eq!(
            broker("mqtt://homeassistant.local").unwrap(),
            ("homeassistant.local".to_string(), 1883)
        );
        assert_eq!(
            broker("mqtt://192.168.178.2:1884/").unwrap(),
            ("192.168.178.2".to_string(), 1884)
        );
    }

    #[test]
    fn a_broker_address_with_anything_else_in_it_is_refused() {
        for url in [
            "mqtts://broker",
            "http://broker",
            "mqtt://user:secret@broker",
            "mqtt://user@broker",
            "mqtt://broker/topic",
            "mqtt://broker?client_id=x",
        ] {
            assert!(broker(url).is_err(), "{url} must be refused");
        }
    }

    #[test]
    fn a_jpeg_is_sent_as_it_is() {
        let directory = std::env::temp_dir().join(format!("mqtt-photo-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let jpeg = directory.join("a.jpg");
        let png = directory.join("b.png");
        let bytes = include_bytes!("../../assets/test_loading.jpeg");
        std::fs::write(&jpeg, bytes).unwrap();
        std::fs::write(&png, b"\x89PNG\r\n\x1a\n").unwrap();

        assert_eq!(photo_payload(&jpeg).unwrap(), bytes);
        assert!(
            photo_payload(&png).is_err(),
            "a PNG would show as a broken image"
        );
        assert!(photo_payload(&directory.join("missing.jpg")).is_err());
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn a_device_id_keeps_only_what_topics_allow() {
        assert_eq!(sanitize_device_id("Display.local"), "display_local");
        assert_eq!(sanitize_device_id("living-room_2"), "living-room_2");
        assert_eq!(sanitize_device_id("küche/1"), "k_che_1");
    }
}
