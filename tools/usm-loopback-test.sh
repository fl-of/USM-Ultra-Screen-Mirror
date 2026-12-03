#!/usr/bin/env bash
# USM — receiver self-test: does the client actually receive and decode?
#
# The Phase 2 probe starts a receiver with no sender, so it can only prove
# that the client starts. This script closes that gap: it runs a sender and
# a receiver on the same machine over the loopback interface, so the whole
# chain — UDP, reassembly, keyframe detection, appsrc, h264parse, the
# hardware decoder — is exercised without a second computer.
#
# Usage:
#   ./tools/usm-loopback-test.sh [stream.h264] [sink]
#
#   stream.h264  pre-encoded H.264 to send (default: the probe's stream)
#   sink         fake | software | convert | direct   (default: fake)
#
# "fake" decodes with the hardware decoder and discards the pictures, which
# is the right choice on the Chromebook.

set -u

HERE="$(cd "$(dirname "$0")" && pwd)"
ROOT="$(dirname "$HERE")"

SRC="${1:-${TMPDIR:-/tmp}/usm-probe/test-768p60.h264}"
SINK="${2:-fake}"
OUT="${TMPDIR:-/tmp}/usm-loopback"
mkdir -p "$OUT"

# Ports are chosen so the sender's control socket and the receiver's
# control socket do not collide on one host.
CTRL_SENDER=47900
CTRL_RECV=47910
VIDEO=47901

FAILURES=0
pass() { printf 'PASS  %s\n' "$*"; }
fail() { FAILURES=$((FAILURES + 1)); printf 'FAIL  %s\n' "$*"; }
info() { printf '      %s\n' "$*"; }

find_bin() {
  local name="$1"
  if command -v "$name" >/dev/null 2>&1; then
    command -v "$name"
  elif [ -x "$ROOT/target/release/$name" ]; then
    echo "$ROOT/target/release/$name"
  elif [ -x "$ROOT/target/debug/$name" ]; then
    echo "$ROOT/target/debug/$name"
  else
    return 1
  fi
}

HOST_BIN=$(find_bin usm-host) || { echo "usm-host not found — build it first" >&2; exit 2; }
CLIENT_BIN=$(find_bin usm-client) || { echo "usm-client not found — build it first" >&2; exit 2; }

if [ ! -s "$SRC" ]; then
  echo "no test stream at $SRC" >&2
  echo "run tools/usm-recv-probe.sh first, or pass the path as an argument" >&2
  exit 2
fi

info "stream: $SRC"
info "sink:   $SINK"
info "host:   $HOST_BIN"
info "client: $CLIENT_BIN"

cleanup() {
  [ -n "${CLIENT_PID:-}" ] && kill "$CLIENT_PID" 2>/dev/null
  [ -n "${HOST_PID:-}" ] && kill "$HOST_PID" 2>/dev/null
  wait 2>/dev/null
}
trap cleanup EXIT

# --- receiver ---------------------------------------------------------------
"$CLIENT_BIN" --sink "$SINK" \
  --listen "127.0.0.1:$VIDEO" \
  --host "127.0.0.1:$CTRL_SENDER" \
  --control-port "$CTRL_RECV" \
  --stats-interval 2 >"$OUT/client.log" 2>&1 &
CLIENT_PID=$!
sleep 1

# --- sender -----------------------------------------------------------------
"$HOST_BIN" --source-file "$SRC" \
  --peer 127.0.0.1 \
  --control-port "$CTRL_SENDER" \
  --video-port "$VIDEO" \
  --stats-interval 2 >"$OUT/host.log" 2>&1 &
HOST_PID=$!

# Let the stream run for a while.
DURATION="${USM_LOOPBACK_SECONDS:-12}"
sleep "$DURATION"

kill "$HOST_PID" 2>/dev/null
wait "$HOST_PID" 2>/dev/null
HOST_PID=

# --- verdict ----------------------------------------------------------------
echo
echo "--- receiver statistics ---"
grep "usm-client:" "$OUT/client.log" | tail -8

LAST=$(grep "fps pushed" "$OUT/client.log" | tail -1)
PUSHED=$(echo "$LAST" | sed -nE 's/.*: ([0-9.]+) fps pushed.*/\1/p')
DECODED=$(echo "$LAST" | sed -nE 's/.*fps pushed, ([0-9.]+) decoded.*/\1/p')
CONVERTED=$(echo "$LAST" | sed -nE 's/.* decoded, ([0-9.]+) converted.*/\1/p')
DISPLAYED=$(echo "$LAST" | sed -nE 's/.* ([0-9.]+) displayed.*/\1/p')
LOST=$(echo "$LAST" | sed -nE 's/.*lost-frames ([0-9]+).*/\1/p')

if [ -z "$LAST" ]; then
  fail "the receiver never printed a statistics line"
  tail -20 "$OUT/client.log"
elif awk -v p="${PUSHED:-0}" 'BEGIN{exit !(p > 1)}'; then
  pass "the receiver received the stream (${PUSHED} fps pushed)"
else
  fail "the receiver received no frames (${PUSHED:-0} fps pushed)"
fi

if [ -n "${DECODED:-}" ] && awk -v d="$DECODED" 'BEGIN{exit !(d > 1)}'; then
  pass "the decoder produced frames (${DECODED} fps decoded)"
else
  fail "the decoder produced nothing"
fi

if [ "$SINK" = "convert" ]; then
  if [ -n "${CONVERTED:-}" ] && awk -v c="$CONVERTED" 'BEGIN{exit !(c > 1)}'; then
    pass "videoconvert produced frames (${CONVERTED} fps converted)"
  else
    fail "videoconvert produced nothing"
  fi
fi

if [ -n "${DISPLAYED:-}" ] && awk -v r="$DISPLAYED" 'BEGIN{exit !(r > 1)}'; then
  pass "frames reached the sink (${DISPLAYED} fps displayed)"
else
  fail "the decoder rendered nothing"
fi

if grep -q "repaired decoder metadata" "$OUT/client.log"; then
  pass "the decoder metadata was repaired"
fi
if grep -q "gst_video_frame_map_id: assertion 'info->width <= meta->width' failed" \
     "$OUT/client.log"; then
  fail "the metadata assertion is still firing — the repair did not take effect"
fi

if [ "${LOST:-1}" = "0" ]; then
  pass "no frames were lost in the reassembler"
else
  fail "${LOST} frames were lost in the reassembler"
fi

if grep -q "acknowledged HELLO" "$OUT/client.log"; then
  pass "discovery worked: the sender answered the HELLO"
else
  fail "the sender never acknowledged the HELLO"
fi

echo
echo "logs: $OUT/client.log  $OUT/host.log"
if [ "$FAILURES" -eq 0 ]; then
  echo "result: the receive path works"
  exit 0
fi
echo "result: $FAILURES check(s) failed"
exit 1
