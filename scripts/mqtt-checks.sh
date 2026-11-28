#!/usr/bin/env bash
# Checks the Home Assistant integration end to end: a headless frame on a throwaway FTP album,
# publishing to a real Mosquitto broker. Everything listens on 127.0.0.1 only, with test
# credentials, and is torn down again at the end.
#
# What it covers is what the unit tests in src/mqtt cannot: a real broker in between. The frame
# starting before the broker, discovery and states arriving, Home Assistant's birth message, a
# broker restart, the status page, the controls -- display mode, pause, next photo and a setting
# the broker keeps across a restart -- the photo on screen by name and, when asked for, as an
# image, a clean exit saying goodbye, and a killed frame leaving its last will behind.
#
#   BIN     the frame binary, built with --features mqtt,web (default target/debug/syno-photo-frame)
#   PYTHON  a python3 that can import pyftpdlib (default python3)
#   WORK    scratch directory, wiped first (default a fresh mktemp -d)
#
# Needs mosquitto, mosquitto_sub, mosquitto_pub, mosquitto_passwd and curl on the PATH. On Debian
# or Ubuntu: apt-get install mosquitto mosquitto-clients python3-pyftpdlib curl
set -uo pipefail

REPO="$(cd "$(dirname "$0")/.." && pwd)"
BIN="${BIN:-$REPO/target/debug/syno-photo-frame}"
PYTHON="${PYTHON:-python3}"
WORK="${WORK:-$(mktemp -d)}"

BROKER_PORT=18830
FTP_PORT=2199
WEB_PORT=8099
USER_NAME=frame
PASS=checkpass
DEVICE=check
BASE="syno-photo-frame/$DEVICE"
DISCOVERY="homeassistant/device/$DEVICE/config"

pass=0
fail=0

check() { # name expected actual
  if [ "$2" = "$3" ]; then
    echo "PASS  $1"
    pass=$((pass + 1))
  else
    echo "FAIL  $1 -- expected [$2] got [$3]"
    fail=$((fail + 1))
  fi
}

ok() { # name command...
  local name=$1
  shift
  if "$@"; then check "$name" yes yes; else check "$name" yes no; fi
}

cleanup() {
  for pid in ${FRAME:-} ${SUB:-} ${BROKER:-} ${FTPD:-}; do kill "$pid" 2>/dev/null; done
  wait 2>/dev/null
}
trap cleanup EXIT

for tool in mosquitto mosquitto_sub mosquitto_pub mosquitto_passwd curl; do
  command -v "$tool" >/dev/null || { echo "FAIL  $tool is not installed"; exit 1; }
done
"$PYTHON" -c 'import pyftpdlib' 2>/dev/null || { echo "FAIL  $PYTHON cannot import pyftpdlib"; exit 1; }
[ -x "$BIN" ] || { echo "FAIL  no frame binary at $BIN; build it with --features mqtt,web"; exit 1; }

echo "--- setting up in $WORK ---"
rm -rf "$WORK"
mkdir -p "$WORK/mirror" "$WORK/album/Photos"
cp "$REPO/assets/test_loading.jpeg" "$WORK/album/Photos/one.jpg"
cp "$REPO/assets/Loading.jpeg" "$WORK/album/Photos/two.jpg"

ALBUM_ROOT="$WORK/album" FTP_PORT=$FTP_PORT FTP_USER=tester FTP_PASSWORD=testerpass \
  "$PYTHON" "$REPO/scripts/device/test-ftp-server.py" >"$WORK/ftpd.log" 2>&1 &
FTPD=$!

mosquitto_passwd -c -b "$WORK/passwd" "$USER_NAME" "$PASS" 2>/dev/null
cat >"$WORK/mosquitto.conf" <<EOF
listener $BROKER_PORT 127.0.0.1
allow_anonymous false
password_file $WORK/passwd
persistence false
log_dest file $WORK/broker.log
log_type all
EOF

# Run from a copy, because Ubuntu 26.04's apparmor package confines /usr/sbin/mosquitto to config
# under /etc/mosquitto, so the real binary cannot read the files above ("Unable to open config
# file"). AppArmor attaches profiles by path; a copy here runs unconfined, like any other program
# of this user, and needs no sudo.
cp "$(command -v mosquitto)" "$WORK/mosquitto"

start_broker() {
  "$WORK/mosquitto" -c "$WORK/mosquitto.conf" &
  BROKER=$!
  wait_until 10 port_open "$BROKER_PORT" || echo "      the broker did not come up"
}
stop_broker() { kill "$BROKER"; wait "$BROKER" 2>/dev/null; }
port_open() { (exec 3<>"/dev/tcp/127.0.0.1/$1") 2>/dev/null; }

# Every message the broker carries, one per line as "topic payload". mosquitto_sub reconnects by
# itself, so one subscriber outlives the broker restart. The photo itself is binary and would
# break the lines, so it is left out here and fetched on its own.
start_subscriber() {
  mosquitto_sub -h 127.0.0.1 -p $BROKER_PORT -u $USER_NAME -P $PASS -v \
    -t 'syno-photo-frame/#' -t 'homeassistant/#' -T "$BASE/current_photo_image" \
    >>"$WORK/messages.log" 2>&1 &
  SUB=$!
}

# The photo kept on the broker, written to a file; fails when there is none
fetch_photo() {
  rm -f "$WORK/photo.jpg"
  mosquitto_sub -h 127.0.0.1 -p $BROKER_PORT -u $USER_NAME -P $PASS -C 1 -W 3 -N \
    -t "$BASE/current_photo_image" >"$WORK/photo.jpg" 2>/dev/null
  [ -s "$WORK/photo.jpg" ]
}
is_jpeg() { [ "$(head -c 3 "$WORK/photo.jpg" | od -An -tx1 | tr -d ' ')" = "ffd8ff" ]; }

# Stands in for vcgencmd: records what the frame asked the display to do
cat >"$WORK/display-power" <<EOF
#!/bin/sh
echo "\$1" >>"$WORK/power.log"
EOF
chmod +x "$WORK/display-power"
touch "$WORK/power.log"

start_frame() { # log name, then any extra options
  local name=$1
  shift
  SDL_VIDEODRIVER=dummy SYNO_PHOTO_FRAME_PASSWORD=testerpass \
    SYNO_PHOTO_FRAME_MQTT_PASSWORD=$PASS SYNO_PHOTO_FRAME_WEB_PASSWORD=$PASS RUST_LOG=info \
    "$BIN" "ftp://tester@127.0.0.1:$FTP_PORT/Photos" --mirror-dir "$WORK/mirror" \
    --disable-update-check --interval 5 --transition none --web-bind "127.0.0.1:$WEB_PORT" \
    --display-power-command "$WORK/display-power {state}" \
    --mqtt-broker "mqtt://127.0.0.1:$BROKER_PORT" --mqtt-user $USER_NAME \
    --mqtt-device-id $DEVICE "$@" >"$WORK/frame-$name.log" 2>&1 &
  FRAME=$!
}

send() { # control payload [extra mosquitto_pub options]
  local control=$1 payload=$2
  shift 2
  mosquitto_pub -h 127.0.0.1 -p $BROKER_PORT -u $USER_NAME -P $PASS \
    -t "$BASE/$control/set" -m "$payload" "$@"
}

# Polls a condition once a second for up to the given number of seconds
wait_until() { # seconds command...
  local seconds=$1
  shift
  for _ in $(seq "$seconds"); do
    "$@" && return 0
    sleep 1
  done
  "$@"
}

# Line count of the message log, so that a later check only looks at what arrived after it
mark() { wc -l <"$WORK/messages.log"; }
# The first payload on a topic after the given mark, empty when there is none (yet)
payload_after() { # mark topic
  tail -n +$(($1 + 1)) "$WORK/messages.log" | awk -v t="$2" '$1 == t { sub(/^[^ ]+ /, ""); print; exit }'
}
arrives() { # mark topic payload
  [ "$(payload_after "$1" "$2")" = "$3" ]
}
any_on() { # mark topic
  [ -n "$(payload_after "$1" "$2")" ]
}
# The latest payload on a topic after the given mark, for a value that may pass through others
settles_at() { # mark topic payload
  [ "$(tail -n +$(($1 + 1)) "$WORK/messages.log" | awk -v t="$2" '$1 == t { sub(/^[^ ]+ /, ""); last = $0 } END { print last }')" = "$3" ]
}

status() { curl -s --max-time 3 -u "frame:$PASS" "http://127.0.0.1:$WEB_PORT/api/status"; }
thread_activity() { # thread name
  status | "$PYTHON" -c '
import json, sys
threads = json.load(sys.stdin).get("threads", [])
print(next((t["doing"] for t in threads if t["name"] == sys.argv[1]), ""))' "$1" 2>/dev/null
}
activity_says() { thread_activity mqtt | grep -q "$1"; }
display_says() { thread_activity display | grep -q "$1"; }
last_photo_age() {
  status | "$PYTHON" -c 'import json,sys; print(json.load(sys.stdin)["last_photo_shown_seconds_ago"])' 2>/dev/null
}
last_photo_older_than() { [ "$(last_photo_age)" -gt "$1" ] 2>/dev/null; }
last_photo_at_most() { [ "$(last_photo_age)" -le "$1" ] 2>/dev/null; }
power_was() { [ "$(tail -n 1 "$WORK/power.log")" = "$1" ]; }

mirrored_all() {
  curl -s --max-time 3 -u "frame:$PASS" "http://127.0.0.1:$WEB_PORT/api/status" \
    | "$PYTHON" -c 'import json,sys; m=json.load(sys.stdin).get("mirror") or {}; sys.exit(m.get("photos_held") != 2)' 2>/dev/null
}

json_check() { # json python-expression
  printf '%s' "$1" | "$PYTHON" -c "import json,sys; d=json.load(sys.stdin); sys.exit(0 if ($2) else 1)" 2>/dev/null
}

touch "$WORK/messages.log"

echo "--- the frame starts before the broker ---"
start_frame A
ok "the status page says the frame is waiting for the broker" \
  wait_until 15 activity_says "waiting to reconnect"

start_broker
start_subscriber
ok "the frame connects once the broker is up" wait_until 20 activity_says "connected to"
ok "it announces itself" wait_until 10 any_on 0 "$DISCOVERY"
ok "it says it is online" wait_until 5 arrives 0 "$BASE/availability" online
ok "it reports the display on" wait_until 5 arrives 0 "$BASE/display" ON
ok "it reports no stall" wait_until 5 arrives 0 "$BASE/stalled" OFF
ok "it publishes diagnostics" wait_until 5 any_on 0 "$BASE/diagnostics"

config=$(payload_after 0 "$DISCOVERY")
ok "the discovery payload names device and origin" \
  json_check "$config" 'd["dev"]["name"] == "Photo frame (check)" and d["o"]["name"] == "syno-photo-frame"'
ok "every component has a platform and a unique ID" json_check "$config" \
  'all(c.get("p") and (len(c) == 1 or c.get("unique_id") == "syno_photo_frame_check_" + k) for k, c in d["cmps"].items())'
ok "without a motion sensor there is no motion entity" json_check "$config" '"motion" not in d["cmps"]'
ok "the components point at the frame's availability" \
  json_check "$config" 'd["availability"][0]["topic"] == "syno-photo-frame/check/availability"'
ok "the controls are announced" json_check "$config" \
  'd["cmps"]["display_mode"]["p"] == "select" and d["cmps"]["paused"]["p"] == "switch" and d["cmps"]["next_photo"]["p"] == "button"'
ok "the interval is a number the broker keeps" json_check "$config" \
  'd["cmps"]["interval"]["p"] == "number" and d["cmps"]["interval"]["retain"] is True'
ok "without a motion sensor its settings are not offered" json_check "$config" \
  '"motion_hold" not in d["cmps"] and "standby_timeout" not in d["cmps"]'
ok "the display mode starts as automatic" wait_until 3 arrives 0 "$BASE/display_mode" Automatic
ok "without --mqtt-publish-photo the image entity is removed" json_check "$config" \
  'd["cmps"]["current_photo_image"] == {"p": "image"}'
photo_named() { # mark
  json_check "$(tail -n +$(($1 + 1)) "$WORK/messages.log" | awk -v t="$BASE/current_photo" '$1 == t { sub(/^[^ ]+ /, ""); last = $0 } END { print last }')" \
    'd["name"] in ("one.jpg", "two.jpg") and d["path"].endswith(d["name"])'
}
ok "the photo on screen is named" wait_until 15 photo_named 0

echo "--- Home Assistant comes online ---"
ok "the album is mirrored" wait_until 30 mirrored_all
before=$(mark)
mosquitto_pub -h 127.0.0.1 -p $BROKER_PORT -u $USER_NAME -P $PASS -t homeassistant/status -m online
ok "the frame announces itself again within the random delay" wait_until 7 any_on "$before" "$DISCOVERY"
ok "and publishes its states after the announcement" wait_until 3 arrives "$before" "$BASE/display" ON
ok "including the diagnostics" wait_until 3 any_on "$before" "$BASE/diagnostics"
diagnostics=$(payload_after "$before" "$BASE/diagnostics")
ok "the diagnostics count the album" json_check "$diagnostics" \
  'd["album_photos"] == 2 and d["mirrored_photos"] == 2 and isinstance(d["last_photo_change"], int)'

echo "--- the broker restarts and forgets everything ---"
stop_broker
ok "the status page notices" wait_until 10 activity_says "waiting to reconnect"
before=$(mark)
start_broker
ok "the frame reconnects by itself" wait_until 20 activity_says "connected to"
ok "and announces itself to the empty broker" wait_until 10 any_on "$before" "$DISCOVERY"
ok "and says it is online again" wait_until 5 arrives "$before" "$BASE/availability" online

echo "--- the controls ---"
before=$(mark)
send display_mode Off
ok "display mode off is reported back" wait_until 5 arrives "$before" "$BASE/display_mode" Off
ok "the display goes off" wait_until 5 arrives "$before" "$BASE/display" OFF
ok "through the display power command" wait_until 3 power_was 0
ok "the status page says why" wait_until 3 display_says "switched off on request"
before=$(mark)
send display_mode Automatic
ok "back in automatic the display comes on again" wait_until 5 arrives "$before" "$BASE/display" ON
ok "through the display power command, too" wait_until 3 power_was 1

before=$(mark)
send paused ON
ok "pausing is reported back" wait_until 5 arrives "$before" "$BASE/paused" ON
ok "the status page says it is paused" wait_until 5 display_says "paused on request"
ok "the photo stays past its 5 s interval" wait_until 15 last_photo_older_than 7
send next_photo PRESS
ok "next photo shows one at once" wait_until 5 last_photo_at_most 2
ok "and the frame stays paused" wait_until 3 display_says "paused on request"
before=$(mark)
send paused OFF
ok "resuming is reported back" wait_until 5 arrives "$before" "$BASE/paused" OFF

before=$(mark)
send interval 60 -r
ok "a new interval is reported back" wait_until 5 arrives "$before" "$BASE/interval" 60
before=$(mark)
send interval 4
sleep 2
ok "an interval out of range is ignored" test -z "$(payload_after "$before" "$BASE/interval")"

echo "--- a clean exit says goodbye ---"
before=$(mark)
kill -TERM "$FRAME"
wait "$FRAME"
check "the frame exits cleanly on SIGTERM" 0 $?
FRAME=
ok "it says it is offline" wait_until 5 arrives "$before" "$BASE/availability" offline
ok "it disconnects rather than dropping the connection" \
  grep -q "Client syno-photo-frame-$DEVICE disconnected" "$WORK/broker.log"

echo "--- a killed frame leaves its last will ---"
before=$(mark)
start_frame B --mqtt-publish-photo
ok "a second frame connects" wait_until 20 activity_says "connected to"
ok "and says it is online" wait_until 5 arrives "$before" "$BASE/availability" online
# Settles rather than arrives: the frame announces the command line's 5 s on connecting, and the
# kept command only reaches it a moment later
ok "it takes the interval Home Assistant set over the command line" \
  wait_until 5 settles_at "$before" "$BASE/interval" 60
ok "and says so in its log" grep -q "Interval is 60 s as set in Home Assistant; --interval 5 s" "$WORK/frame-B.log"
ok "but starts with the display mode automatic again" \
  wait_until 3 arrives "$before" "$BASE/display_mode" Automatic
config=$(tail -n +$((before + 1)) "$WORK/messages.log" | awk -v t="$DISCOVERY" '$1 == t { sub(/^[^ ]+ /, ""); print; exit }')
ok "with --mqtt-publish-photo the image entity is announced" json_check "$config" \
  'd["cmps"]["current_photo_image"]["p"] == "image"'
ok "and the photo on screen is on the broker" wait_until 15 fetch_photo
ok "as a JPEG" is_jpeg
before=$(mark)
kill -KILL "$FRAME"
wait "$FRAME" 2>/dev/null
FRAME=
ok "the broker says it is offline for it" wait_until 5 arrives "$before" "$BASE/availability" offline
ok "the broker saw the connection drop, not a goodbye" \
  grep -q "Client syno-photo-frame-$DEVICE closed its connection" "$WORK/broker.log"

if [ "$fail" -gt 0 ]; then
  echo
  echo "--- frame log (A) ---"; tail -n 40 "$WORK/frame-A.log"
  echo "--- frame log (B) ---"; tail -n 20 "$WORK/frame-B.log" 2>/dev/null
  echo "--- messages ---"; cut -c1-200 "$WORK/messages.log"
fi
echo
echo "passed $pass, failed $fail"
[ "$fail" -eq 0 ] && exit 0
exit 1
