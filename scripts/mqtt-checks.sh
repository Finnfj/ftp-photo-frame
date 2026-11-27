#!/usr/bin/env bash
# Checks the Home Assistant integration end to end: a headless frame on a throwaway FTP album,
# publishing to a real Mosquitto broker. Everything listens on 127.0.0.1 only, with test
# credentials, and is torn down again at the end.
#
# What it covers is what the unit tests in src/mqtt cannot: a real broker in between. The frame
# starting before the broker, discovery and states arriving, Home Assistant's birth message, a
# broker restart, the status page, a clean exit saying goodbye, and a killed frame leaving its last
# will behind.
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
# itself, so one subscriber outlives the broker restart.
start_subscriber() {
  mosquitto_sub -h 127.0.0.1 -p $BROKER_PORT -u $USER_NAME -P $PASS -v \
    -t 'syno-photo-frame/#' -t 'homeassistant/#' >>"$WORK/messages.log" 2>&1 &
  SUB=$!
}

start_frame() { # log name
  SDL_VIDEODRIVER=dummy SYNO_PHOTO_FRAME_PASSWORD=testerpass \
    SYNO_PHOTO_FRAME_MQTT_PASSWORD=$PASS SYNO_PHOTO_FRAME_WEB_PASSWORD=$PASS RUST_LOG=info \
    "$BIN" "ftp://tester@127.0.0.1:$FTP_PORT/Photos" --mirror-dir "$WORK/mirror" \
    --disable-update-check --interval 5 --transition none --web-bind "127.0.0.1:$WEB_PORT" \
    --mqtt-broker "mqtt://127.0.0.1:$BROKER_PORT" --mqtt-user $USER_NAME \
    --mqtt-device-id $DEVICE >"$WORK/frame-$1.log" 2>&1 &
  FRAME=$!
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

mqtt_activity() {
  curl -s --max-time 3 -u "frame:$PASS" "http://127.0.0.1:$WEB_PORT/api/status" | "$PYTHON" -c '
import json, sys
threads = json.load(sys.stdin).get("threads", [])
print(next((t["doing"] for t in threads if t["name"] == "mqtt"), ""))' 2>/dev/null
}
activity_says() { mqtt_activity | grep -q "$1"; }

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
  'all(c.get("p") and c.get("unique_id") == "syno_photo_frame_check_" + k for k, c in d["cmps"].items())'
ok "without a motion sensor there is no motion entity" json_check "$config" '"motion" not in d["cmps"]'
ok "the components point at the frame's availability" \
  json_check "$config" 'd["availability"][0]["topic"] == "syno-photo-frame/check/availability"'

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
start_frame B
ok "a second frame connects" wait_until 20 activity_says "connected to"
ok "and says it is online" wait_until 5 arrives "$before" "$BASE/availability" online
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
