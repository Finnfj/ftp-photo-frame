# Home Assistant integration: research note

**Baseline:** branch `main`, commit `d518dec` ("Mirror the album locally and show only from the
mirror"), working tree clean. Written 2026-11-27. No source code was changed for this note. Code
references are `file:line` at that commit.

**Question behind it.** The frame is a full-screen SDL2 slideshow on a Raspberry Pi Zero 2 W (417
MB RAM, SD card, Debian bookworm, flaky Wi-Fi) at `display.local`, started from an `@reboot` cron
entry rather than systemd. With the `motion-sensor` feature it reads a PIR sensor on a GPIO pin and
switches the display to **standby** when nobody is there. We want Home Assistant (HA) to see that
sensor, as a `binary_sensor`, with as little added weight as possible. Second, we want to know which
controls (display on/off, next/previous photo, pause, brightness, current photo as an image,
diagnostics) a lightweight integration could carry, and what the current code would need for each.

**This note does not propose a design.** It records what the code does today and what the primary
sources say about each integration path, flags where they disagree or say nothing, and labels
folklore. Each section ends with a short "what this means for this frame". The choice belongs in an
ADR.

**Conventions used here.** Normative = a specification implementations must follow (the MQTT
standard). Documented behaviour = a project's own documentation or source (HA docs, docs.rs, crate
source). Folklore = found only in forum posts or blogs. "Inferred" = this note's own reasoning from
the cited sources, not a measurement; nothing here was measured on the device. HA's developer docs
moved during this research: `developers.home-assistant.io` now answers with a 301 to
`contributors.home-assistant.io` (observed 2026-11-27), so developer-doc links below use the new
host.

---

## 1. What the frame has today

### 1.1 Motion and standby state

- **The sensor.** `GpioMotionSensor` reads one pin, pulled down so that a disconnected pin reads
  as no motion (`src/standby/gpio_sensor.rs:21`), and reports `pin.is_high()`
  (`src/standby/gpio_sensor.rs:28`). It exists only on Linux with the `motion-sensor` feature
  (`src/standby/mod.rs:15-16`, `Cargo.toml` `[features]` and the `rppal` target dependency).
- **Sampling and debounce.** The sensor is read at most every `POLL_INTERVAL` = 200 ms
  (`src/standby/mod.rs:19`). Motion counts only after the pin has been high continuously for
  `DEBOUNCE_DURATION` = 500 ms (`src/standby/mod.rs:23`, `is_motion_confirmed` at `:147`). A read
  error counts as motion, so a broken sensor keeps the display on (`src/standby/mod.rs:149`).
- **Presence and standby.** The display goes to standby once no confirmed motion has been seen for
  `--motion-sensor-timeout` (default 300 s, `src/cli.rs:91-96`), and wakes on the next confirmed
  motion (`Sensing::update`, `src/standby/mod.rs:129-145`). So two signals exist: **debounced
  motion** (true for as long as the pin stays high) and **presence held for the timeout**
  (`DisplayState::Awake`/`Asleep`, `src/standby/mod.rs:44-48`).
- **Both are private.** `Standby` (`src/standby/mod.rs:67`) is created in `main`
  (`src/main.rs:65-77`) and moved into `slideshow_loop`, which owns it on the main thread and calls
  `standby.update()` once per iteration (`src/lib.rs:370`). Its only output is the returned
  `DisplayState`. Nothing records motion or display state anywhere another thread can read it;
  `Diagnostics` gets the string "display asleep, nobody is watching" while asleep (`src/lib.rs:371`)
  and nothing about motion.
- **The sensor is not read while the main loop is busy.** `update()` only runs when the loop comes
  round. The loop sleeps 100 ms between checks (`src/lib.rs:74`), but while it uploads a texture and
  plays a transition (`src/lib.rs:441-442`; a crossfade lasts 1 s, `src/transition.rs:20`) it does
  not read the sensor. Inferred: a motion edge can be noticed up to roughly a second late during a
  photo change, on top of the 500 ms debounce.
- **Display power is a command, not a state.** `CommandDisplayPower` runs
  `vcgencmd display_power {state}` by default (`src/cli.rs:288`, `src/standby/display_power.rs:49-59`).
  The frame records the state it *asked for* even when the command failed
  (`src/standby/mod.rs:170-172`); it never reads back what the panel is actually doing. A
  `DisplayPower` is only constructed when `--motion-sensor-gpio` is given (`src/main.rs:65-77`);
  without a sensor, `Standby::disabled()` has no way to switch the display at all.
- **Drop restores the display.** Dropping `Standby` while asleep switches the display back on
  (`src/standby/mod.rs:105-114`).

### 1.2 Slideshow state

- **No pause, next or previous.** The only pause is standby (`src/lib.rs:370-377`). A photo is
  changed when `--interval` has elapsed and the fetcher thread has one ready (`src/lib.rs:387-404`).
- **One photo is prefetched.** The fetcher thread decodes the next photo and blocks on a
  `sync_channel(1)` until the display takes it (`src/lib.rs:352`, the fetcher at `:461-519`).
- **The display sequence is consumed.** `Slideshow::get_next_photo` pops entries off
  `photo_display_sequence` (`src/slideshow.rs:169`) and keeps no history.
- **The photo's identity is dropped.** The mirror hands the slideshow a `MirroredPhoto { key }`
  (`src/mirror.rs:140`), but `BytesPhoto` carries only `bytes` and `info`
  (`src/slideshow.rs:252-257`), and the display reports `diagnostics.photo_shown("a photo")` with a
  literal rather than a name (`src/lib.rs:450`). What is on screen exists only as the decoded,
  rotated and background-filled `current_image` held by the main loop.
- **Brightness.** Nothing in the code. The README points to a separate project that drives a
  TSL2591 light sensor for this (README, "Auto Brightness").

### 1.3 The existing HTTP server

- **Gated twice.** The `web` feature (`tiny_http`, `base64`, `subtle`, `url`) and `--web-password`.
  It is refused for Synology and Immich share links (`src/lib.rs:160-167`), so it only exists with
  an FTP album.
- **Plain HTTP, basic auth.** `tiny_http` is built without TLS (`Cargo.toml` comment on
  `tiny_http`). Credentials are compared in constant time (`src/web/routes.rs:374-390`); a failed
  login sleeps 500 ms (`src/web/routes.rs:175`, `:353`). The `Host` header must be an IP literal,
  `localhost` or a `.local` name, and the port must match (`src/web/routes.rs:397-422`). Requests
  that change something also need an `X-Photo-Frame` header and, if an `Origin` is sent, a matching
  one (`src/web/routes.rs:34`, `:357-370`).
- **Single-threaded.** `serve` handles one request at a time on purpose, because one FTP session
  carries one transfer at a time (`src/web/mod.rs:86-91`). Inferred: a status request queues behind
  any thumbnail render, listing or upload in progress.
- **`/api/status`** reads only in-memory values (`src/web/routes.rs:226-231`) and returns version,
  feature flags (including `motion_sensor`), uptime, per-thread activity and its age, the age of the
  last photo shown and fetched, album size and mirror statistics (`status_json`,
  `src/web/routes.rs:308-338`). It does not carry motion, presence or display state.
- **Other routes** serve the album: `/`, `/api/list`, `/api/thumbnail`, `/api/photo` (an original
  from the FTP server, not the photo on screen), and the guarded POSTs `/api/upload`, `/api/delete`,
  `/api/mkdir`, `/api/rmdir` (`src/web/routes.rs:188-301`).

### 1.4 What is already in the dependency tree

`Cargo.lock` at the baseline already holds `tokio` 1.53.1, `tokio-util` 0.7.19, `futures-util`
0.3.34, `tokio-rustls` 0.26.5, `rustls` 0.23.44 with `aws-lc-rs`, `bytes`, `thiserror` 2,
`serde_json`, `hyper` and `reqwest` 0.13.5, because `reqwest`'s default `default-tls` feature
enables rustls with aws-lc-rs and its `blocking` feature enables `tokio/sync`
([reqwest 0.13.5 features](https://docs.rs/crate/reqwest/0.13.5/features)). The blocking client
runs a tokio runtime of its own: `ClientHandle::new` spawns a thread named
`reqwest-internal-sync-runtime` and builds a `new_current_thread().enable_all()` runtime in it
([reqwest source, blocking/client.rs around lines 1418-1473](https://docs.rs/reqwest/0.13.5/src/reqwest/blocking/client.rs.html)).
The module docs say only that it blocks the calling thread and must not be used inside an async
runtime ([reqwest::blocking](https://docs.rs/reqwest/0.13.5/reqwest/blocking/index.html)); the
thread is visible only in the source. So "would this pull in tokio?" is already answered: it is in
every build.

For scale only: the newest aarch64 release binary in `target/` is 18.9 MB unstripped, built
2026-11-15, which is before the baseline commit, with unknown features. No binary was built for
this note, and no size delta below is measured.

### What this means for this frame

- **Nothing an integration needs is reachable from outside the main thread today.** Motion,
  presence and display state live inside `Standby`, owned by the slideshow loop. Every path below,
  push or pull, first needs that state published somewhere shared, the way `Diagnostics` already is
  for the web app (`src/diagnostics.rs:1-9` states that rule: reading it must never wait on anything
  that can be stuck).
- **There are two candidate "motion" signals,** and they mean different things (section 2).
- **The web server is narrower than it looks:** FTP albums only, plain HTTP, single-threaded behind
  FTP work. A path that depends on it inherits all three.
- **Async runtime cost is already paid.** A client crate that brings tokio brings a second runtime
  thread, not a new dependency.

---

## 2. PIR semantics: what HA expects versus what the frame has

### 2.1 HA's device classes

The `binary_sensor` docs define `motion` as "Shows whether motion is detected" and `occupancy` as
"Shows whether a room or area is occupied"; both render `on` as *Detected* and `off` as *Clear*.
`presence` is different again: "Shows whether someone is home", rendered *Home*/*Away*
([binary_sensor](https://www.home-assistant.io/integrations/binary_sensor/)). The page says nothing
about hold time, delay or debounce.

### 2.2 The hardware's own hold time

The README recommends the HC-SR501. Adafruit's guide for this sensor type describes a
retriggering mode (jumper H) in which the output stays high "the entire time that something is
moving", recommended "for most applications", and a non-retriggering mode (L) that "turns on and
off every second or so". The TIME trimpot sets how long the output stays high after movement, from
about 2.5 s to about 250 s, and the sensor needs 30-60 s to stabilise after power-on
([Adafruit, Testing a PIR](https://learn.adafruit.com/pir-passive-infrared-proximity-motion-sensor/testing-a-pir)).
So the pin is already a held signal whose hold is a screw on the board, not a setting the frame
knows.

### 2.3 Where HA can add a hold

- MQTT binary sensor `off_delay`: "For sensors that only send `on` state updates (like PIRs), this
  variable sets a delay in seconds" after which the state returns to off; `expire_after` marks the
  state expired when it is not updated in time, and by default "the sensor's state never expires"
  ([binary_sensor.mqtt](https://www.home-assistant.io/integrations/binary_sensor.mqtt/)).
- Template binary sensors: `delay_on`, `delay_off`, and `auto_off` (which "Requires a trigger")
  ([template](https://www.home-assistant.io/integrations/template/)).

### What this means for this frame

- **Debounced motion maps to `motion`;** it is on while the PIR's output is held high, so its
  on-time is set by the trimpot plus the frame's 500 ms debounce.
- **Presence held for `--motion-sensor-timeout` maps to `occupancy`;** it is the frame's own
  decision that the room is empty, and it is what drives standby. Exposing only this one gives HA
  edges at most once per timeout; exposing only raw motion leaves HA to rebuild the timeout.
- **The hold can live in three places** (the trimpot, the frame's timeout, HA's `off_delay` or
  `delay_off`), and the sources give no rule for which should own it. That is a design choice.
- **Edges are rare and the state is binary,** so the volume of updates is low on any push path;
  on a polled path the hold length decides whether a short visit is seen at all (section 6).

---

## 3. MQTT with HA MQTT Discovery

### 3.1 What the MQTT standard guarantees (normative, MQTT 3.1.1)

From [MQTT 3.1.1 (OASIS Standard)](https://docs.oasis-open.org/mqtt/mqtt/v3.1.1/os/mqtt-v3.1.1-os.html):

- **Last Will.** The server publishes the client's Will Message on, among others, "An I/O error or
  network failure detected by the Server", when "The Client fails to communicate within the Keep
  Alive time", or when the client closes the connection without DISCONNECT (§3.1.2.5). A clean
  DISCONNECT deletes the Will [MQTT-3.1.2-8]. With Will Retain set, it is published retained
  [MQTT-3.1.2-17].
- **Keep Alive.** If the server receives nothing within one and a half times the keep-alive
  period it "MUST disconnect the Network Connection to the Client as if the network had failed"
  [MQTT-3.1.2-24] (§3.1.2.10).
- **Retained messages.** The server "MUST store the Application Message and its QoS, so that it can
  be delivered to future subscribers" [MQTT-3.3.1-5]; a retained message with a zero-byte payload
  removes the stored one [MQTT-3.3.1-10, -11] (§3.3.1.3).
- **QoS 0** is "At most once delivery" (§3.3.1.2). **Clean session** 1 discards the previous
  session [MQTT-3.1.2-6] (§3.1.2.4), including any queued messages.

### 3.2 HA discovery

From [HA MQTT integration](https://www.home-assistant.io/integrations/mqtt/):

- **Topic:** `<discovery_prefix>/<component>/[<node_id>/]<object_id>/config`.
- **Device discovery vs single component.** "A device can send a discovery payload to expose all
  components for a device"; the root must carry a `device` (`dev`) mapping and an `origin` (`o`)
  mapping, which "are mandatory and cannot be overridden at the entity/component level", and the
  entities go under `components` (`cmps`), each with a platform `p` and its own options. "If you use
  a device with multiple components, it is recommended to use MQTT device discovery", which "reduces
  the number of messages sent, and allows you to send the device information only once." A single
  component payload configures one entity. The page has no version note; the 2024.11 release notes
  announce device-based discovery as new in that release
  ([HA 2024.11](https://www.home-assistant.io/blog/2024/11/06/release-202411/)).
- **`unique_id`.** "Entity components must have a `unique_id`" for device discovery; "the device
  information is only used when the entity has a `unique_id`"; a device needs at least one of
  `identifiers` or `connections`. With a `unique_id` the entity lands in the entity registry and can
  be renamed from the UI.
- **Removal.** Publishing an empty (retained) payload to the discovery topic removes the component
  or device.
- **Supported platforms** include binary sensor, button, camera, image, light, number, select,
  sensor, switch and update (32 in all).

### 3.3 Availability, birth and will

- HA itself sends `online`/`offline` to `homeassistant/status` by default, and the LWT "will be
  sent both in case of a clean disconnect ... and in case of an unclean disconnect". A device
  "should subscribe to the Birth message" and re-publish its discovery when it sees `online`,
  ideally after "some random delay"; "After the configs have been published, the state topics will
  need an update, so they need to be republished."
  ([HA MQTT](https://www.home-assistant.io/integrations/mqtt/)). The page does not state the QoS or
  retain flag HA uses for its own birth message.
- The alternative is to publish discovery **retained**, so the broker replays it when HA
  reconnects. The same page warns that retained configs stay "even when the device or service stops
  working" and "can create ghost entities that keep coming back".
- Entities take `availability_topic` (or a list under `availability`) with `payload_available`
  `online` and `payload_not_available` `offline` by default; the device announces itself with a
  birth message and sets a Will at the broker
  ([binary_sensor.mqtt](https://www.home-assistant.io/integrations/binary_sensor.mqtt/)).
- **Retained state is a point where HA's pages pull in different directions.** The binary sensor
  page says that with a retained state message the sensor gets "an instant state update after
  subscription", otherwise the initial state is `unknown`. The sensor page adds that retained values
  are replayed when HA restarts and, where `expire_after` is used, "it is not recommended to retain
  the sensor's state payload", because the sensor could come back with an expired state; HA "will
  store and restore the sensor's state for you"
  ([sensor.mqtt](https://www.home-assistant.io/integrations/sensor.mqtt/)). And the discovery
  section says state must be republished after configs anyway. The docs do not say which to prefer
  for a motion sensor.

### 3.4 What happens when something drops

| Event | What the sources say happens | Source |
|---|---|---|
| Frame loses Wi-Fi | Broker notices within 1.5 x keep-alive, publishes the Will; HA marks entities unavailable if `availability` points at it | MQTT §3.1.2.5, §3.1.2.10; HA MQTT |
| Frame crashes | Same as above (no DISCONNECT sent) | MQTT §3.1.2.5 |
| Frame exits cleanly | DISCONNECT deletes the Will, so the frame must publish `offline` itself first | MQTT [MQTT-3.1.2-8] |
| Broker restarts | Client reconnects; with clean session, queued QoS 0 messages are gone; retained messages survive only if the broker persists them (broker-specific, not in the standard) | MQTT §3.1.2.4; rumqttc source below |
| HA restarts | HA publishes `online` on `homeassistant/status`; device re-sends discovery and state, or retained ones are replayed | HA MQTT |
| Edge during outage | QoS 0 publish while disconnected is lost; state is correct again only once republished after reconnect | MQTT §3.3.1.2 (inferred for this case) |

Inferred: on this frame, which runs from cron and is not restarted on failure, a crash would leave
HA showing the device unavailable until the next reboot. That is visible, which matches ADR 0001's
stance of making a stuck state visible rather than hiding it. A **stall** (glossary: process alive,
photos not changing) would still look `online`, because the MQTT thread would still be pinging;
only a diagnostics value such as the age of the last photo shown would tell it apart.

### 3.5 Component schemas for the secondary controls

- **switch:** `command_topic` (required), optional `state_topic`; without a state topic the switch
  is optimistic; `retain` defaults to false ([switch.mqtt](https://www.home-assistant.io/integrations/switch.mqtt/)).
- **button:** HA publishes `payload_press` (default `PRESS`) to `command_topic`; `retain` defaults
  to false ([button.mqtt](https://www.home-assistant.io/integrations/button.mqtt/)).
- **number:** `command_topic`, `state_topic`, `min` 1, `max` 100, `step` 1, `mode` auto/box/slider
  by default ([number.mqtt](https://www.home-assistant.io/integrations/number.mqtt/)).
- **light:** `default`, `json` or `template` schema; `brightness_command_topic`,
  `brightness_scale` default 255 ([light.mqtt](https://www.home-assistant.io/integrations/light.mqtt/)).
- **sensor:** `entity_category` "must be `diagnostic` for sensors" when set; `json_attributes_topic`
  takes a JSON object as attributes ([sensor.mqtt](https://www.home-assistant.io/integrations/sensor.mqtt/)).
- **image:** either `image_topic`, whose messages "should contain the full contents of an image
  file" (raw, or base64 with `image_encoding: b64`), or `url_topic`, which carries a URL HA then
  downloads; mutually exclusive; `content_type` defaults to `image/jpeg`; `unique_id` is "Required
  when used with device-based discovery". No size limit or warning is given
  ([image.mqtt](https://www.home-assistant.io/integrations/image.mqtt/)). The page does not say
  whether HA can authenticate when it downloads from `url_topic`.
- **camera:** each message on `topic` is a whole image file; no statement on size or streaming
  ([camera.mqtt](https://www.home-assistant.io/integrations/camera.mqtt/)).
- select also exists as a platform (listed on the MQTT page); it was not needed for any control in
  section 9, so its page was not read.

### 3.6 Rust clients

**`rumqttc` 0.25.1** (2025-11-21, Apache-2.0, MSRV 1.64; previous release 0.25.0 on 2025-09-09,
before that 0.24.0 on 2024-02-27; [crates.io versions](https://crates.io/crates/rumqttc/versions)).
MQTT 3.1.1 and 5 ([repo README](https://github.com/bytebeamio/rumqtt); 105 open issues and 85 open
PRs when read).

- **Dependencies** ([docs.rs](https://docs.rs/crate/rumqttc/0.25.1)): required `bytes`,
  `fixedbitset`, `flume`, `futures-util`, `log`, `thiserror`, `tokio`, `tokio-stream`,
  `tokio-util`. Against this repo's `Cargo.lock`, the new ones are `flume`, `fixedbitset` and
  `tokio-stream` (inferred from the lockfile, not from a build).
- **TLS is on by default.** `default = ["use-rustls"]`, which enables `tokio-rustls/default`,
  `rustls-webpki`, `rustls-pemfile` and `rustls-native-certs`; `use-native-tls` and `websocket` are
  opt-in ([crates.io 0.25.1 metadata](https://crates.io/api/v1/crates/rumqttc/0.25.1)). rumqttc asks
  for `rustls-webpki ^0.102.8` while this lockfile has 0.103.15, so with TLS enabled a second
  webpki version would be compiled in (inferred from version requirements). With
  `default-features = false` none of the TLS crates come in. The docs' FAQ notes that TLS to a bare
  IP with a self-signed certificate fails because of a rustls limitation
  ([rumqttc docs](https://docs.rs/rumqttc/0.25.1/rumqttc/)).
- **Sync API exists, and still runs tokio.** `Client::new` builds a
  `runtime::Builder::new_current_thread().enable_all()` runtime and hands it to `Connection`
  ([client.rs around lines 262-265, 433-440](https://docs.rs/rumqttc/0.25.1/src/rumqttc/client.rs.html)).
  `Client::publish` blocks when the request channel is full, `try_publish` does not; `Connection`
  offers `iter()`, `recv()` and `recv_timeout()`. The docs: "Looping on
  `connection.iter()`/`eventloop.poll()` is necessary to run the event loop and make progress", so a
  dedicated thread has to drive it.
- **Reconnection is lazy and has no backoff.** The docs promise "Automatic reconnections by just
  continuing the `eventloop.poll()`/`connection.iter()` loop." The source shows what that means: on
  error the network is dropped and the next `poll()` connects again immediately; if the broker's
  CONNACK says no session is present, pending requests are cleared; no delay is inserted between
  attempts ([eventloop.rs around lines 128-178, 306-319](https://docs.rs/rumqttc/0.25.1/src/rumqttc/eventloop.rs.html)).
  No resubscription logic is visible in that file. Inferred: on a Wi-Fi drop a naive loop spins, so
  the caller has to sleep between failed polls, and has to re-subscribe and republish after every
  CONNACK.
- **Defaults that matter here** ([lib.rs around lines 507-529, 592-599](https://docs.rs/rumqttc/0.25.1/src/rumqttc/lib.rs.html)):
  keep-alive 60 s, clean session true, `max_incoming_packet_size` and `max_outgoing_packet_size`
  both **10 KiB**, request channel capacity 10, connection timeout 5 s. Keep-alive below 1 s
  (other than zero) panics. Inferred: a whole JPEG on an `image` or `camera` topic would exceed the
  default outgoing limit, which can be raised.

**`rumqttc-next` family** (`rumqttc-v4-next` 0.34.0, 2026-08-13, Apache-2.0): a fork at
`github.com/thehouseisonfire/rumqtt`, first published 2026-03-23, published by a single account
([crates.io](https://crates.io/crates/rumqttc-v4-next)). It releases more often than upstream; no
source was found on who maintains it or why it forked.

**`paho-mqtt` 0.14.0** (2026-03-26, MSRV 1.75; [docs.rs](https://docs.rs/crate/paho-mqtt/0.14.0)).
MQTT 5, 3.1.1 and 3.1, with async, token/wait and synchronous APIs, runtime-agnostic. It wraps the
Paho C library: default features `bundled` and `ssl`; "The _bundled_ feature requires `CMake` and a
C compiler for the target", SSL needs the target's OpenSSL or `vendored-ssl` (which needs Perl and
make) ([paho.mqtt.rust README](https://github.com/eclipse-paho/paho.mqtt.rust)). crates.io lists
the licence as **EPL-2.0**. The FSF says EPL 2.0 "without this designation remains incompatible
with the GPL", the designation being a Secondary License notice
([FSF licence list](https://www.gnu.org/licenses/license-list.html)). The repository also contains
an `edl-v10` file, but the README does not say whether the Rust crate is dual-licensed. This project
is GPL-3.0-or-later (`Cargo.toml`), so this is an open licensing question rather than a settled
incompatibility. Cross-compiling C and OpenSSL for aarch64 adds to a build that already fights the
SDL2 link step.

**Hand-rolled MQTT 3.1.1.** CONNECT (with Will), PUBLISH QoS 0, SUBSCRIBE and PINGREQ over a
blocking `TcpStream` is a small part of the standard. No crate was evaluated for this; the trade is
owning reconnection, keep-alive timing and packet framing in this repo. Noted only as the far end of
the "fewest dependencies" axis.

### 3.7 The broker

HA does not include a broker; this path needs one. The HA Mosquitto add-on authenticates against HA
users or its own `logins` list and "does not support anonymous logins"; it listens on 1883 (and
1884 for websockets) unencrypted and on 8883/8884 with TLS once `certfile` and `keyfile` are set;
HA's MQTT integration then shows up as discovered
([Mosquitto add-on docs](https://github.com/home-assistant/addons/blob/master/mosquitto/DOCS.md)).
The page does not say which HA installation types can run add-ons.

### What this means for this frame

- **It is the only path in this note where HA marks the frame unavailable on its own** when the Pi
  drops off Wi-Fi or crashes, with a delay of up to 1.5 x keep-alive.
- **Proper device and entities with `unique_id`s, and every secondary control has a schema.** The
  device identifier must be stable across reboots; the code has nothing like that today (a MAC
  address or `/etc/machine-id` are the usual candidates, neither read anywhere at the baseline).
- **Code in this repo:** a thread that owns the connection, sleeps between failed polls, and on
  each CONNACK and each HA `online` publishes availability, discovery and current state; plus the
  shared state from section 1. **Config in HA:** none beyond the broker and the MQTT integration.
- **Weight:** rumqttc without TLS adds three small crates and a second current-thread tokio runtime
  thread; with TLS it adds a duplicate `rustls-webpki`. paho-mqtt adds a C library and possibly
  OpenSSL. None of this was measured.
- **Retain policy and the birth handshake are where the HA docs leave a choice open** (3.3).

---

## 4. HA REST API pushed from the device

[REST API](https://contributors.home-assistant.io/core/internals/rest-api/) (formerly on
developers.home-assistant.io):

- "Every request needs an access token in the `Authorization` header"; scripts use a long-lived
  token created on the user profile. Long-lived tokens "are valid for 10 years, and are used
  exactly like an access token"
  ([auth API](https://contributors.home-assistant.io/core/internals/auth-api/)). Neither page
  describes per-token scopes, so the token can do whatever its user can.
- `POST /api/states/<entity_id>`: "This only changes what Home Assistant shows. It does not talk to
  the device, and the next update of the entity overwrites it."
- `POST /api/events/<event_type>` fires an event and is marked **Admin**; "Events are stored in the
  database".
- The page opens with: "The REST API is good for simple, one-off requests from scripts and other
  systems. For anything that needs to stay connected or follow changes, use the WebSocket API."
- **What the docs do not say:** whether a state set this way survives an HA restart, and whether it
  gets a registry entry or a device. Folklore holds that such an entity has no `unique_id`, cannot
  be edited in the UI, and disappears on restart until the next POST; no primary source for this
  was found.

### What this means for this frame

- **Zero new dependencies:** `reqwest` blocking is already used by the frame.
- **Latency is one HTTP request per edge.** No availability: if the frame goes away while the
  sensor is `on`, HA keeps showing `on`; there is no Will and no expiry (an HA-side automation
  could add one).
- **An HA restart may blank the entity until the next edge,** which with a 300 s presence timeout
  can be a while; the docs are silent, so this needs checking against a real HA before it is relied
  on.
- **Auth is a 10-year token with the user's full rights stored on the Pi,** where the FTP and web
  passwords already sit in a 0600 file.
- **No device, no `unique_id`:** the "proper entities" requirement is not met.

---

## 5. HA webhook trigger

[Webhook](https://www.home-assistant.io/integrations/webhook/): the address is `/api/webhook/`
followed by the ID; `allowed_methods` defaults to POST and PUT; `local_only` defaults to true ("only
accept requests from your local network"). "A webhook doesn't need a password or a token. Anyone who
knows the webhook ID can send a request to it", so "Treat a webhook ID like a password", and
"Don't use webhooks for automations that are destructive, or that can create safety issues". HA
"almost always answers a webhook request with `200 OK`, so that nobody can find out whether a
webhook ID exists". Payloads arrive as `trigger.json`, `trigger.data` or `trigger.query`.

A webhook only triggers an automation; it creates no entity on its own. A **trigger-based template
binary sensor** can be driven by it: "The state, including attributes, of trigger-based template
entities is restored when Home Assistant is restarted", entities take a `unique_id`, `auto_off`
works only with a trigger, and in the UI a helper can be attached to an existing device
([template](https://www.home-assistant.io/integrations/template/)).

Folklore: when `allowed_methods` was introduced (HA 2023.5,
[release notes](https://www.home-assistant.io/blog/2023/05/03/release-20235/)), community threads
reported 405 responses for disabled methods where the PR text said 200; the current docs say "almost
always" 200, so the frame cannot use the response to detect a wrong ID.

### What this means for this frame

- **No token on the Pi, no new dependency:** a POST with `reqwest` per edge.
- **The entity is defined in HA's YAML** (or UI helper), which gives it a `unique_id` and restart
  persistence that the REST API push lacks. There is no device from the frame's side and no
  availability; `auto_off` can cover a missed `off`.
- **Failures are silent by design:** a mistyped ID or an HA that is down both look like success or
  a connection error, never a clear rejection.
- **Commands cannot flow back** this way; controls would need another path.

---

## 6. Built-in RESTful integrations polling the existing server

- **`rest`:** one request shared by several sensors and binary sensors, `scan_interval` default
  30 s, `timeout` default 10 s after which "the sensor will become `unavailable`", basic or digest
  auth, `rest.reload` available ([rest](https://www.home-assistant.io/integrations/rest/)). The page
  states no minimum interval and does not mention devices.
- **`binary_sensor.rest`:** basic/digest auth, `headers`, `device_class`, `value_template`,
  `unique_id` ("allows changing the `name`, `icon` and `entity_id` from the web interface"),
  `timeout` 10 s; for several values from one endpoint it points to `rest`
  ([binary_sensor.rest](https://www.home-assistant.io/integrations/binary_sensor.rest/)).
- **`rest_command`:** turns an HTTP request into an action; methods get/patch/post/put/delete,
  headers, payload, basic/digest auth, `timeout` 10 s; the response (`status`, `content`,
  `headers`) is available to automations
  ([rest_command](https://www.home-assistant.io/integrations/rest_command/)).
- **`command_line`:** runs a command inside the HA container, `scan_interval` 30 s,
  `command_timeout` 15 s, `unique_id` supported
  ([command_line](https://www.home-assistant.io/integrations/command_line/)).
- **Generic camera:** a still-image URL with basic or digest auth, set up from the UI
  ([generic](https://www.home-assistant.io/integrations/generic/)). The page gives no default fetch
  interval for stills.

### What this means for this frame

- **Latency is the poll interval.** Motion is seen up to 30 s late by default, and an on/off pair
  shorter than the interval is missed outright. That makes polling a poor fit for raw `motion` and a
  tolerable one for the 300 s presence signal (section 2), unless the interval is cut, which turns
  into steady load on a single-threaded server and a Pi on Wi-Fi.
- **Auth fits what exists:** HA's basic auth matches the web app's, and HA reaching the frame by IP
  or `display.local` passes the `Host` check. `rest_command` would need to send `X-Photo-Frame` to
  get past `guarded` for POSTs, which its `headers` option allows.
- **It only works for FTP albums with `--web-password`,** on plain HTTP, and a status poll waits
  behind any FTP request in progress (section 1.3).
- **`/api/status` already feeds a diagnostics sensor** with `json_attributes`, with no frame changes;
  motion and display state would need adding to it.
- **Entities have `unique_id`s but no device; availability comes from timeouts only.** Code in this
  repo is smallest of all paths (a field or two in `status_json`, plus routes for controls); config
  lives in HA YAML.

---

## 7. Custom HA integration (custom_components, HACS)

- **Manifest:** `zeroconf` matches mDNS service types and should filter generic types like
  `_http._tcp.local.` by `name` or `properties`; `iot_class` `local_push` means the device "tells
  Home Assistant when something changes", `local_polling` that HA "asks for updates at an interval";
  `version` is required for custom integrations; `requirements` are pip packages pinned exactly
  ([manifest](https://contributors.home-assistant.io/core/integrations/manifest/)).
- **Config flow:** "Every integration in core needs a config flow"; a zeroconf step must "Always ask
  the user to confirm"; `async_set_unique_id` takes an ID that "must be a string, stable, and not
  something the user can change", and `_abort_if_unique_id_configured` can update the host of an
  existing entry ([config flow](https://contributors.home-assistant.io/core/integrations/config-flow/)).
  The page does not say whether custom integrations must have one.
- **HA's own stance on custom code:** the loader logs "We found a custom integration %s which has
  not been tested by Home Assistant. This component might cause stability problems..." for every
  custom integration, and refuses to load one without a `version` key (`CUSTOM_WARNING` and
  `Integration.resolve_from_root` in
  [homeassistant/loader.py](https://github.com/home-assistant/core/blob/dev/homeassistant/loader.py)).
- **HACS:** one integration per repository under `custom_components/<domain>/`, manifest keys
  `domain`, `documentation`, `issue_tracker`, `codeowners`, `name`, `version`, and brand assets are
  required; releases are preferred but optional ([HACS](https://hacs.xyz/docs/publish/integration/)).

### What this means for this frame

- **It gives the best HA-side result**: a real device, discovery with a confirm dialog, entities
  with `unique_id`s, and either push or poll. It can talk to whatever the frame exposes.
- **It is a second project in a second language.** Python on the HA side, a repository and brand
  assets for HACS, and a dependency on HA's internal integration API, which changes with HA releases
  (inferred; the contributors' blog is where such changes are announced, not reviewed here).
- **Zeroconf discovery needs the frame to advertise a service.** The frame advertises nothing
  today; `display.local` resolves because of the OS's hostname, not a service record. An Avahi
  service file would do it without code (inferred, not checked against this Pi's configuration).
- **The frame-side API it would talk to does not exist yet** in a form that carries motion or
  pushes changes; it would be the HTTP server (FTP-only, polled) or something new.

---

## 8. ESPHome native API, and HomeKit/Matter

### 8.1 ESPHome native API

- **Protocol:** "a custom TCP protocol using protocol buffers", port 6053, optional encryption with
  a 32-byte key; "Normally the client, such as Home Assistant, opens the TCP connection to the
  device." The page links the protocol definitions and names aioesphomeapi as the Python
  implementation, and says nothing about stability for third parties
  ([ESPHome API](https://esphome.io/components/api/)).
- **The definition is the source file:** [api.proto](https://github.com/esphome/esphome/blob/dev/esphome/components/api/api.proto)
  frames each message as a zero byte, a VarInt size, a VarInt type and a protobuf payload; Hello
  carries `api_version_major`/`minor`, and a major mismatch disconnects. Its header records that
  password authentication was removed in ESPHome 2026.1.0, and the binary sensor listing marks the
  former `unique_id` field as reserved. Camera images (`CameraImageResponse`) and button commands
  exist.
- **A Rust implementation exists:** `esphome-native-api` 3.1.0 (2026-11-06, MIT), server and client,
  built on tokio, prost, noise-protocol and noise-rust-crypto. Its README: "This is still work in
  progress, so the API surface may change", the server abstraction is "(work in progress)", and it
  "only supports one ESPHome protocol version"; its feature list carries one flag per ESPHome
  release from `version_2025_2_1` to `version_2026_10_2`
  ([docs.rs](https://docs.rs/crate/esphome-native-api/3.1.0),
  [crates.io](https://crates.io/api/v1/crates/esphome-native-api/3.1.0)).

**What this means for this frame:** it is feasible, and it would give a native HA device that HA
connects to and watches. But it means tracking a protocol whose only specification is another
project's source and which changes with its releases, through a work-in-progress crate whose
versions track ESPHome's. The dependency cost (prost, a Noise implementation) is larger than
rumqttc's.

### 8.2 HomeKit and Matter

- **HomeKit Device** pairs with "Works with HomeKit" accessories using their pairing code, and an
  accessory can be paired "to a single controller at once"
  ([homekit_controller](https://www.home-assistant.io/integrations/homekit_controller/)). The Rust
  HAP crate `hap` has not released since 0.1.0-pre.15 in 2022 ([crates.io](https://crates.io/crates/hap)).
- **Matter** in HA needs the Matter server app, "currently the only supported option" on HA OS; it
  "relies on (local) IPv6 and mDNS (multicast traffic)"; commissioning needs the setup code and
  "only works in the Home Assistant Companion app", over the phone's Bluetooth; test devices prompt
  about an "Uncertified Accessory" ([Matter](https://www.home-assistant.io/integrations/matter/)).
  `rs-matter` is at 0.4.1 (2026-09-17) ([crates.io](https://crates.io/crates/rs-matter)).

**What this means for this frame:** both are built for certified consumer devices and phone-based
pairing. Each adds a commissioning flow, cryptography and, for Matter, an IPv6 and multicast
dependency on a Wi-Fi link that is already the weak point. Out of proportion for one binary sensor.

---

## 9. Secondary controls: what the code would need

"State" means: shared somewhere another thread can read it, which none of these are today
(section 1).

| Control | What the code has | What it would need | Paths that can carry it |
|---|---|---|---|
| Motion / occupancy | Debounced motion and timeout presence, private to `Standby` on the main thread | Publish both, or one, to shared state; read on edges | All |
| Display on/off | `CommandDisplayPower`, only with a sensor; state is the last request, not readback | A command path into the main loop; a rule for how an HA command and motion interact (motion would wake the display within 200 ms otherwise); a `DisplayPower` even without a sensor | MQTT switch, custom integration, ESPHome; HTTP route + `rest_command` |
| Next photo | One photo prefetched in `sync_channel(1)` | A flag the main loop checks to skip the rest of the interval; the photo is usually already decoded | MQTT button, custom integration, ESPHome; HTTP route + `rest_command` |
| Previous photo | Sequence is popped and discarded; prefetched photo would be stale | A history of keys, a way to tell the fetcher which key to load next, and discarding the prefetched one | Same as next |
| Pause | Only standby pauses | A flag the main loop treats like "interval not yet elapsed"; `Diagnostics` should say paused, not "waiting", or a pause would read as a stall | MQTT switch, custom integration, ESPHome; HTTP route |
| Brightness | Nothing; `vcgencmd display_power` is on/off only; README defers to a separate TSL2591 project | Either a hardware path (DDC/CI or a panel-specific tool, behind a command template like the power one) or software dimming in SDL; neither exists | MQTT number or light, custom integration |
| Current photo as image | Photo key dropped before display; only the decoded screen image exists | Carry the key through `BytesPhoto`; serve the mirrored original by key or encode the screen image. Over MQTT `image_topic` a multi-MB payload per change exceeds rumqttc's 10 KiB default and costs airtime every interval; `url_topic` needs an HTTP route HA can fetch (auth not documented) | MQTT image/camera, generic camera over HTTP, custom integration |
| Diagnostics | `/api/status`: thread activity ages, last photo shown/fetched, mirror stats | Nothing for HTTP polling; for push, publish a subset periodically. Motion and display state are missing from it | `rest` with `json_attributes`, MQTT sensor with `entity_category: diagnostic`, custom integration |

---

## 10. Comparison

"New deps" are relative to the baseline `Cargo.lock`. Nothing in this table was measured on the
device.

| | MQTT + Discovery | REST API push | Webhook + template | Polling built-in REST | Custom integration | ESPHome API |
|---|---|---|---|---|---|---|
| Motion latency | Push, one LAN hop | Push, one HTTP request | Push, one HTTP request | Up to `scan_interval` (30 s default); short motion missed | Push or poll, as built | Push over HA's connection |
| Frame offline | Will + availability: entity unavailable within 1.5 x keep-alive | Last state stays, no availability | Last state stays; `auto_off` can cap it | Unavailable after 10 s timeout | As built | HA sees the connection drop |
| HA restart | Birth-triggered republish, or retained replay | Not documented; folklore says entity lost until next push | State restored (documented) | Next poll | As built | HA reconnects |
| Broker restart | Client reconnects; must republish | n/a | n/a | n/a | n/a | n/a |
| Auth | Broker user/password, TLS optional | 10-year user token on the Pi | Secret webhook ID, LAN-only default | Existing basic auth, plain HTTP | As built | Optional 32-byte key |
| New deps (frame) | rumqttc: `flume`, `fixedbitset`, `tokio-stream`, second tokio runtime thread; + duplicate webpki with TLS. paho: C lib, maybe OpenSSL | None | None | None (needs `web` feature) | None to few | tokio-based crate + prost + Noise |
| New infrastructure | Broker (Mosquitto add-on) | None | None | None | Python repo, HACS | None |
| Code in this repo | Connection thread, discovery JSON, republish logic | Small | Small | Smallest | Whatever API it talks to | Largest, version-tracking |
| Config in HA | None after broker setup | Automations only | YAML/UI template entity + automation | YAML per entity | Install + config flow | Add device |
| Device + `unique_id` | Yes (device discovery) | No | `unique_id` yes, device only via UI helper | `unique_id` yes, no device | Yes | Yes |
| Controls back to frame | Yes, all schemas | No | No | `rest_command` to new routes | Yes | Yes |
| Works for Synology/Immich albums | Yes | Yes | Yes | No (web app is FTP-only) | Depends on frame API | Yes |

Plain trade-offs, not a decision:

- MQTT is the only path that gives availability, a device and controls with no HA-side code, and it
  costs a broker plus a reconnect/republish loop in this repo.
- The webhook path has the lowest cost on both sides and survives HA restarts, but has no
  availability, no device from the frame, and no way back.
- Polling costs nothing in the frame but suits only the slow presence signal, and only for FTP
  albums with the web app on.
- A custom integration gives the nicest HA result in exchange for a second codebase in Python.
- ESPHome, HomeKit and Matter are feasible on paper and disproportionate here.

---

## Where the sources are solid, thin, or contradictory

| Topic | State of evidence |
|---|---|
| MQTT Will, keep-alive, retain | **Solid, normative.** MQTT 3.1.1 states each rule with a conformance ID. |
| HA discovery and availability | **Solid but leaves choices open.** The MQTT pages contradict each other in emphasis on retained state (instant state vs "not recommended" with `expire_after` vs "republish after config"). HA's birth QoS/retain is not stated on the page. The device-discovery version comes from release notes, not the docs page. |
| rumqttc behaviour | **Docs thinner than the source.** "Automatic reconnections" in the docs means "reconnect on next poll, no backoff, pending cleared without a session" in `eventloop.rs`. Resubscription was not confirmed either way. |
| reqwest's internal runtime | **Source only.** The docs do not mention the thread; the source does. |
| REST API state persistence | **Docs silent.** The "lost on restart, no unique_id" belief is folklore here. |
| Webhook responses | **Docs and folklore differ.** Docs say "almost always" 200; 2023-era community posts report 405s. |
| paho-mqtt licence vs GPL | **Unsettled.** crates.io says EPL-2.0, the repo carries an EDL file, the README does not say how they apply. |
| ESPHome protocol stability | **No statement either way.** The proto file records removals and reserved fields; the Rust crate tracks ESPHome versions with feature flags. |
| PIR hold time | **Vendor guide only** (Adafruit), with "approx" figures; this sensor's actual setting is unknown. |
| Custom integration maintenance | **HA states its stance in code** (loader warning, version gate); the churn rate itself was not researched. |

---

## Open questions for the user

1. Which signal should HA see: debounced **motion**, the frame's **presence** after the timeout
   (what drives standby), or both? And should the hold time live on the trimpot, in the frame, or in
   HA?
2. Is running an MQTT broker acceptable? Is the Mosquitto add-on available, i.e. does this HA
   install run add-ons?
3. Must the integration work for Synology/Immich albums too, or is FTP-with-web-app enough? That
   decides whether the existing HTTP server can be the transport.
4. Which secondary controls are actually wanted? Display on/off needs a rule for HA overriding the
   motion sensor, and "previous" needs a history the slideshow does not keep.
5. Is a crash showing as `unavailable` in HA the desired behaviour while the frame still runs from
   cron without restart-on-failure, and should a **stall** be detectable from HA (it would need the
   last-photo age, not just availability)?
6. Is TLS to the broker or to HA required on this LAN, given that the web app is already plain
   HTTP?
7. Is a Python custom integration something you are willing to maintain alongside this repo?
