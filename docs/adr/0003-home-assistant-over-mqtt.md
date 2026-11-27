# Talk to Home Assistant over MQTT with device discovery

The frame reports motion to Home Assistant and takes a few commands from it (display mode, pause,
next photo, its timing settings). It does this as an MQTT client, announcing itself through Home
Assistant's MQTT discovery, even though that puts a broker into a setup that otherwise has none
and a second tokio runtime thread into a process on a 417 MB Pi Zero 2 W. MQTT is the only option
that gives all three of these without any Python on the Home Assistant side: a proper device with
stable entity IDs, an entity that turns **unavailable** by itself when the frame crashes or drops
off Wi-Fi (the broker publishes the frame's last will), and commands back to the frame. The
evidence is in `docs/research/home-assistant-integration.md`, at commit `d518dec`.

The integration reads a shared frame state and writes to a command channel into the slideshow
loop. Neither depends on MQTT or on the album's backend, so the integration works for Synology,
Immich and FTP albums alike, and another adapter could use the same two pieces.

## Considered options

- **Webhook trigger plus a template binary sensor.** Cheapest on both sides, and its state
  survives a Home Assistant restart, but it has no availability and no way to send commands, and a
  mistyped webhook ID fails silently because Home Assistant answers 200 regardless.
- **Pushing states to Home Assistant's REST API.** No new dependencies, but it needs a long-lived
  token with the user's full rights stored on the Pi, and it creates no device and no unique ID.
- **Home Assistant polling the web app.** Nothing new in the frame, but the default 30 s poll
  misses short motion, and the web app exists only for FTP albums.
- **A custom Home Assistant integration.** The best result inside Home Assistant, paid for with a
  second codebase in Python.

## Consequences

Running a broker (the Mosquitto add-on) is a requirement for the integration. The frame must never
wait on that broker: a broker that is down, at startup or later, is retried in the background and
reported through the diagnostics, and the slideshow carries on.

The availability that comes from the last will reports crashes and lost connections, not a
**stall**, because a stalled frame stays connected. The frame therefore publishes a separate stall
sensor, computed from the diagnostics.
