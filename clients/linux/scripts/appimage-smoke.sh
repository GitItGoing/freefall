#!/usr/bin/env bash
# Start a built AppImage the way a user does, offline, and check what it
# prints: the brain with the scripted demo model, the client with the
# simulated screen (--fake) in dry-run, and stop.
# Nothing on a real screen is captured or touched, no key is read, and
# HOME is a throwaway folder.
#
#   clients/linux/scripts/appimage-smoke.sh <Freefall-...AppImage>
#
# Linux only. Needs PipeWire's library and a free port 8765 on 127.0.0.1.
set -euo pipefail

if [ $# -ne 1 ] || [ ! -f "$1" ]; then
  echo "usage: appimage-smoke.sh <AppImage>" >&2
  exit 2
fi
IMAGE=$(readlink -f "$1")
SCRATCH=$(mktemp -d "${TMPDIR:-/tmp}/freefall-smoke.XXXXXXXX")
BRAIN=""
stop_brain() {
  # The runtime waits for AppRun in a child process, so end the whole group.
  if [ -n "$BRAIN" ]; then
    kill -- "-$BRAIN" 2>/dev/null || true
    wait "$BRAIN" 2>/dev/null || true
    BRAIN=""
  fi
}
cleanup() {
  local result=$?
  stop_brain
  if [ "$result" -ne 0 ]; then
    for log in "$SCRATCH"/*.log; do
      [ -e "$log" ] || continue
      printf -- '--- %s\n' "${log##*/}" >&2
      cat "$log" >&2
    done
  fi
  rm -rf -- "$SCRATCH"
}
trap cleanup EXIT

fail() {
  echo "appimage smoke: $*" >&2
  exit 1
}
listening() { (exec 3<>"/dev/tcp/127.0.0.1/$1") 2>/dev/null; }

# run <name> <seconds> <args...>: one launch, its output in <name>.log. No
# FUSE needed. The runtime unpacks into a folder named after the image, so each
# launch gets its own TMPDIR: none shares files with the brain still running.
mkdir "$SCRATCH/home"
run() {
  local name=$1 limit=$2
  shift 2
  mkdir -p "$SCRATCH/tmp-$name"
  local result=0
  timeout --kill-after=5 "$limit" env -i PATH="$PATH" HOME="$SCRATCH/home" TMPDIR="$SCRATCH/tmp-$name" \
    FREEFALL_PROVIDER=fake:demo FREEFALL_DECIDER=local \
    "$IMAGE" --appimage-extract-and-run "$@" >"$SCRATCH/$name.log" 2>&1 </dev/null || result=$?
  rm -rf -- "$SCRATCH/tmp-$name"
  return "$result"
}
has() { grep -qF -- "$2" "$SCRATCH/$1.log" || fail "$1 did not print: $2"; }
hasnt() { ! grep -qF -- "$2" "$SCRATCH/$1.log" || fail "$1 printed: $2"; }
dry_run_ok() {
  has "$1" "ok=true"
  has "$1" "say: This is a dry run."
  hasnt "$1" "ok=false"
}

! listening 8765 || fail "port 8765 is taken: close the other Freefall first"

mkdir "$SCRATCH/tmp-brain"
setsid env -i PATH="$PATH" HOME="$SCRATCH/home" TMPDIR="$SCRATCH/tmp-brain" \
  "$IMAGE" --appimage-extract-and-run brain --provider fake:demo --decider local \
  >"$SCRATCH/brain.log" 2>&1 </dev/null &
BRAIN=$!
for _ in $(seq 300); do
  grep -qF "brain listening" "$SCRATCH/brain.log" && break
  kill -0 "$BRAIN" 2>/dev/null || fail "the brain exited"
  sleep 0.2
done
has brain "provider=fake:demo"
has brain "bundled in Freefall AppImage"
echo "ok: brain"

run client 60 client --fake --mode dry-run --text hi || fail "the client failed"
dry_run_ok client
echo "ok: client dry run"

run stop 60 stop || fail "stop failed"
[ -f "$SCRATCH/home/.freefall/stop" ] || fail "stop left no stop file"
echo "ok: stop"

stop_brain
for _ in $(seq 50); do
  listening 8765 || break
  sleep 0.1
done
! listening 8765 || fail "the brain still listens after it was stopped"

# No subcommand: AppRun starts its own brain, proves it, and stops it.
run whole 90 --fake --mode dry-run --text hi || fail "the AppImage run failed"
has whole "brain verified"
dry_run_ok whole
! listening 8765 || fail "the brain AppRun started was left running"
echo "ok: AppImage with its own brain"
echo "appimage smoke: PASS"
