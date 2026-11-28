#!/usr/bin/env bash
# Runs what CI runs, from Windows, inside WSL, and reports a status that can be trusted.
#
#   wsl -d Ubuntu-24.04 --cd "<this checkout>" -- bash scripts/wsl-check.sh [check|test|mqtt]...
#
#   check   make check: rustfmt, clippy with and without features, all tests (the default)
#   test    make test; FILTER narrows it, e.g. FILTER=mirror:: bash scripts/wsl-check.sh test
#   mqtt    build with mqtt and web, then scripts/mqtt-checks.sh against a real broker
#
# Why a script: a command passed inline through `wsl bash -lc '...'` loses its shell variables
# on the way in, $? and ${PIPESTATUS[@]} included, so a failing run can read as passing. Here the
# variables live inside the file, and each step ends on a RESULT line from its own exit status.
#
#   CARGO_TARGET_DIR  defaults to ~/target-spf: a Linux path, so WSL and Windows builds do not
#                     fight over target/
#   PYTHON            a python3 that can import pyftpdlib, for mqtt (default python3)
set -uo pipefail

cd "$(dirname "$0")/.." || exit 99
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$HOME/target-spf}"

failed=0
step() { # name command...
  local name=$1
  shift
  "$@"
  local status=$?
  echo "RESULT $name exit=$status"
  [ "$status" -eq 0 ] || failed=1
}

mqtt() {
  cargo build --locked --features mqtt,web || return
  BIN="$CARGO_TARGET_DIR/debug/syno-photo-frame" bash scripts/mqtt-checks.sh
}

[ $# -gt 0 ] || set -- check
for what in "$@"; do
  case "$what" in
    check) step check make check ;;
    test) step test make test FILTER="${FILTER:-}" ;;
    mqtt) step mqtt mqtt ;;
    *) echo "unknown step: $what (check, test or mqtt)" >&2; exit 2 ;;
  esac
done

echo "RESULT all exit=$failed"
exit "$failed"
