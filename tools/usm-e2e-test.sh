#!/usr/bin/env bash
# USM — end-to-end test: Lenovo (sender) -> Wi-Fi -> Chromebook (receiver).
#
# Two halves that are run on the two machines. The receiver half measures
# the CPU the whole receive chain uses, because that number decides whether
# the software conversion is acceptable or a GPU path is needed.
#
#   On the Chromebook (receiver):
#       ./tools/usm-e2e-test.sh receiver <lenovo-ip> [sink]
#
#   On the Lenovo (sender):
#       ./tools/usm-e2e-test.sh sender <chromebook-ip> [--test-source]
#
# "sink" is one of auto | direct | convert | gl | software | fake
# (default: convert — the path the Phase 2 probe proved works).
#
# The sender needs the portal dialog approved by a human unless
# --test-source is given.

set -u

HERE="$(cd "$(dirname "$0")" && pwd)"
ROOT="$(dirname "$HERE")"

MODE="${1:-}"
PEER="${2:-}"
SINK="${3:-convert}"
EXTRA="${3:-}"

FAILURES=0
pass() { printf 'PASS  %s\n' "$*"; }
fail() { FAILURES=$((FAILURES + 1)); printf 'FAIL  %s\n' "$*"; }
warn() { printf 'WARN  %s\n' "$*"; }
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

# CPU accounting from /proc, so GNU time is not needed.
CLK_TCK=$(getconf CLK_TCK 2>/dev/null || echo 100)
cpu_ticks() { awk '{print $14+$15}' "/proc/$1/stat" 2>/dev/null || echo 0; }

case "$MODE" in
receiver)
  [ -n "$PEER" ] || { echo "usage: $0 receiver <sender-ip> [sink]" >&2; exit 2; }
  CLIENT_BIN=$(find_bin usm-client) || { echo "usm-client not found" >&2; exit 2; }
  OUT="${TMPDIR:-/tmp}/usm-e2e"
  mkdir -p "$OUT"

  info "sender:   $PEER"
  info "sink:     $SINK"
  info "duration: ${USM_E2E_SECONDS:-20} s"

  "$CLIENT_BIN" --sink "$SINK" --host "$PEER" --stats-interval 2 \
    >"$OUT/client.log" 2>&1 &
  PID=$!
  trap 'kill $PID 2>/dev/null' EXIT

  sleep 2
  T0=$(date +%s.%N); C0=$(cpu_ticks "$PID")
  sleep "${USM_E2E_SECONDS:-20}"
  T1=$(date +%s.%N); C1=$(cpu_ticks "$PID")
  kill "$PID" 2>/dev/null; wait "$PID" 2>/dev/null

  ELAPSED=$(awk -v a="$T0" -v b="$T1" 'BEGIN{printf "%.2f", b-a}')
  TICKS=$((C1 - C0))
  CPU=$(awk -v t="$TICKS" -v k="$CLK_TCK" -v e="$ELAPSED" \
        'BEGIN{printf "%.1f", (t/k/e)*100}')

  echo
  echo "--- receiver statistics ---"
  grep "usm-client:" "$OUT/client.log" | tail -8

  LAST=$(grep "fps pushed" "$OUT/client.log" | tail -1)
  PUSHED=$(echo "$LAST" | sed -nE 's/.*: ([0-9.]+) fps pushed.*/\1/p')
  DECODED=$(echo "$LAST" | sed -nE 's/.*fps pushed, ([0-9.]+) decoded.*/\1/p')
  CONVERTED=$(echo "$LAST" | sed -nE 's/.* decoded, ([0-9.]+) converted.*/\1/p')
  DISPLAYED=$(echo "$LAST" | sed -nE 's/.* ([0-9.]+) displayed.*/\1/p')
  LOST=$(echo "$LAST" | sed -nE 's/.*lost-frames ([0-9]+).*/\1/p')

  echo
  info "CPU used by the whole receive chain: ${CPU}% of one core over ${ELAPSED}s"

  if [ -z "$LAST" ]; then
    fail "the receiver never printed a statistics line"
    tail -20 "$OUT/client.log"
  else
    if awk -v p="${PUSHED:-0}" 'BEGIN{exit !(p > 1)}'; then
      pass "the receiver received the stream (${PUSHED} fps pushed)"
    else
      fail "the receiver received no frames (${PUSHED:-0} fps pushed)"
      info "is the sender running, and is the port reachable?"
      tail -20 "$OUT/client.log"
    fi
    if awk -v d="${DECODED:-0}" 'BEGIN{exit !(d > 1)}'; then
      pass "the decoder produced frames (${DECODED} fps decoded)"
    else
      fail "the decoder produced nothing (${DECODED:-0} fps decoded)"
    fi
    if [ "$SINK" = "convert" ]; then
      if awk -v c="${CONVERTED:-0}" 'BEGIN{exit !(c > 1)}'; then
        pass "videoconvert produced frames (${CONVERTED} fps converted)"
      else
        fail "videoconvert produced nothing (${CONVERTED:-0} fps converted)"
      fi
      if awk -v c="${CONVERTED:-0}" -v d="${DECODED:-1}" \
           'BEGIN{exit !(d > 0 && c >= 0.9 * d)}'; then
        pass "conversion kept up with decoding"
      else
        warn "conversion fell behind decoding (${CONVERTED:-0} vs ${DECODED:-0} fps)"
      fi
    fi
    if awk -v r="${DISPLAYED:-0}" 'BEGIN{exit !(r > 1)}'; then
      pass "frames reached the sink (${DISPLAYED} fps displayed)"
    else
      fail "no frames reached the sink (${DISPLAYED:-0} fps displayed)"
    fi
    if awk -v r="${DISPLAYED:-0}" -v d="${DECODED:-1}" \
         'BEGIN{exit !(d > 0 && r >= 0.9 * d)}'; then
      pass "the sink received the decoded frames"
    else
      warn "the sink received fewer frames than the decoder produced"
    fi
    if [ "${LOST:-1}" = "0" ]; then
      pass "no frames were lost in the reassembler"
    else
      fail "${LOST} frames were lost in the reassembler"
    fi
  fi

  if grep -q "repaired decoder metadata" "$OUT/client.log"; then
    pass "the decoder metadata was repaired: $(grep -m1 'repaired decoder metadata' "$OUT/client.log")"
  elif grep -q "could not repair decoder metadata" "$OUT/client.log"; then
    fail "$(grep -m1 'could not repair decoder metadata' "$OUT/client.log")"
  fi
  if grep -q "gst_video_frame_map_id: assertion 'info->width <= meta->width' failed" \
       "$OUT/client.log"; then
    fail "the metadata assertion is still firing — the repair did not take effect"
  fi
  if grep -q "(BLACK)" "$OUT/client.log"; then
    warn "the decoder is producing uniformly black pictures — check the repair and the sender"
  fi
  if echo "$LAST" | grep -qE "meta repairs [0-9]+, failures [1-9]"; then
    fail "some decoder metadata repairs failed"
  fi

  if awk -v c="$CPU" 'BEGIN{exit !(c < 50)}'; then
    pass "the receive chain uses ${CPU}% of one core — comfortable on this SoC"
  else
    warn "the receive chain uses ${CPU}% of one core — a GPU path may be worth it"
  fi

  echo
  echo "logs: $OUT/client.log"
  if [ "$FAILURES" -eq 0 ]; then
    echo "result: the end-to-end path works"
    exit 0
  fi
  echo "result: $FAILURES check(s) failed"
  exit 1
  ;;

sender)
  [ -n "$PEER" ] || { echo "usage: $0 sender <receiver-ip> [--test-source]" >&2; exit 2; }
  HOST_BIN=$(find_bin usm-host) || { echo "usm-host not found" >&2; exit 2; }
  OUT="${TMPDIR:-/tmp}/usm-e2e"
  mkdir -p "$OUT"

  info "receiver: $PEER"
  if [ "$EXTRA" = "--test-source" ]; then
    info "source:   test pattern (no portal dialog needed)"
    "$HOST_BIN" --test-source --peer "$PEER" --stats-interval 2 \
      >"$OUT/host.log" 2>&1
  else
    info "source:   the desktop — approve the portal dialog when it appears"
    "$HOST_BIN" --peer "$PEER" --stats-interval 2 >"$OUT/host.log" 2>&1
  fi
  ;;

*)
  cat >&2 <<EOF
usage:
  $0 receiver <sender-ip> [sink]     run on the Chromebook
  $0 sender   <receiver-ip> [--test-source]   run on the Lenovo
EOF
  exit 2
  ;;
esac
