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
#   CARGO_TARGET_DIR  a Linux path, so WSL and Windows builds do not fight over target/. Defaults
#                     to ~/target-spf for the main checkout and ~/target-spf-<folder name> for a
#                     git worktree, so agents working in parallel worktrees neither wait on each
#                     other's cargo lock nor rebuild each other's sources. A worktree's first run
#                     is a cold build of several minutes and about 12 GB.
#   PYTHON            a python3 that can import pyftpdlib, for mqtt (default python3)
set -uo pipefail

cd "$(dirname "$0")/.." || exit 99
# `wsl -- bash script` is not a login shell, so rustup's PATH entry is missing without this
[ -f "$HOME/.cargo/env" ] && . "$HOME/.cargo/env"
if [ -f .git ]; then # a worktree's .git is a file pointing at the main checkout's
  default_target="$HOME/target-spf-$(basename "$PWD")"
else
  default_target="$HOME/target-spf"
fi
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$default_target}"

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
