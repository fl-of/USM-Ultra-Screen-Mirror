#!/usr/bin/env bash
# USM Phase 2 — receiver probe for the ASUS Chromebook CM1406 (MT8189).
#
# Read-only with respect to the system: it inspects devices and writes only to
# a temporary directory. It does open short-lived Wayland windows when testing
# the display paths, so run it from a Hyprland session.
#
# Usage:
#   ./tools/usm-recv-probe.sh              # full probe
#   ./tools/usm-recv-probe.sh --no-display # decode only, no windows
#   ./tools/usm-recv-probe.sh --gen-only   # only produce the test stream
#
# Results are printed and also written to $OUT/summary.txt.
# Each test keeps its own log in $OUT; last.log is a copy of the most recent.
#
# Exit status: 0 = every check passed, 1 = at least one check failed.

set -u

OUT="${TMPDIR:-/tmp}/usm-probe"
mkdir -p "$OUT"
SUMMARY="$OUT/summary.txt"
: > "$SUMMARY"

DISPLAY_TESTS=1
GEN_ONLY=0
case "${1:-}" in
  --no-display) DISPLAY_TESTS=0 ;;
  --gen-only)   GEN_ONLY=1 ;;
  "")           ;;
  *) echo "unknown option: $1" >&2; exit 2 ;;
esac

FAILURES=0
pass() { printf 'PASS  %s\n' "$*" | tee -a "$SUMMARY"; }
fail() {
  FAILURES=$((FAILURES + 1))
  printf 'FAIL  %s\n' "$*" | tee -a "$SUMMARY"
}
warn() { printf 'WARN  %s\n' "$*" | tee -a "$SUMMARY"; }
info() { printf '      %s\n' "$*" | tee -a "$SUMMARY"; }
head1() { printf '\n== %s ==\n' "$*" | tee -a "$SUMMARY"; }

have() { command -v "$1" >/dev/null 2>&1; }

# Run a command with a wall-clock timeout; keep its output in a named log and
# report the elapsed seconds.
run_timed() {
  local name="$1"; shift
  local secs="$1"; shift
  local t0 t1
  t0=$(date +%s.%N)
  timeout "$secs" "$@" >"$OUT/$name.log" 2>&1
  local rc=$?
  t1=$(date +%s.%N)
  cp "$OUT/$name.log" "$OUT/last.log"
  awk -v a="$t0" -v b="$t1" 'BEGIN{printf "%.2f", b-a}'
  return $rc
}

# ---------------------------------------------------------------------------
# Test stream generation
# ---------------------------------------------------------------------------
#
# Two rules, both learned the hard way on the Chromebook:
#
#   1. Each attempt writes to its own unique temporary file and the result is
#      moved into place with `mv` (atomic within one filesystem). A failed
#      attempt must never leave a half-written file where the next attempt
#      will look for it: `filesink` creates and truncates its output during
#      the state change to PAUSED, i.e. *before* the upstream encoder is
#      opened, so a failing v4l2h264enc leaves a 0-byte file behind.
#
#   2. ffmpeg runs with -nostdin -y. Without them it asks
#      "File '...' already exists. Overwrite? [y/N]" when it finds an
#      existing output file and, with nothing on stdin, aborts with
#      "Not overwriting - exiting" / "Error opening output files: File
#      exists". That is a hard failure, not a prompt the user can answer.
#
# The function returns 0 only when a non-empty file exists at $SRC afterwards.

generate_test_stream() {
  local src="$1"

  local gst_tmp="$OUT/.gst-$$.h264.tmp"
  local ff_tmp="$OUT/.ffmpeg-$$.h264.tmp"
  local gen_tmp=""
  local method=""
  local bytes=0

  info "output directory:    $OUT"
  info "final stream path:   $src"
  info "temporary files:     $gst_tmp , $ff_tmp"

  # Start from a known state: displace anything an earlier run left behind so
  # the decode stages can only ever see a stream produced by *this* run.
  if [ -e "$src" ]; then
    mv -f "$src" "$src.previous"
    info "displaced the previous test stream to $src.previous"
  fi

  rm -f "$gst_tmp" "$ff_tmp"

  # --- attempt 1: the Chromebook's own hardware encoder --------------------
  if have gst-launch-1.0 && gst-inspect-1.0 v4l2h264enc >/dev/null 2>&1; then
    local gst_cmd=(gst-launch-1.0 -q videotestsrc num-buffers=600
                   ! video/x-raw,width=1366,height=768,framerate=60/1
                   ! videoconvert ! v4l2h264enc ! h264parse
                   ! video/x-h264,stream-format=byte-stream,alignment=au
                   ! filesink location="$gst_tmp")
    {
      printf 'command:'
      printf ' %q' "${gst_cmd[@]}"
      printf '\nfinal output path:    %s\n' "$src"
      printf 'temporary output path: %s\n' "$gst_tmp"
    } >"$OUT/gen-gst.log"
    info "attempt 1: ${gst_cmd[*]}"
    if "${gst_cmd[@]}" >>"$OUT/gen-gst.log" 2>&1 && [ -s "$gst_tmp" ]; then
      gen_tmp="$gst_tmp"
      method="v4l2h264enc"
    else
      warn "attempt 1 (v4l2h264enc) produced no usable stream — see $OUT/gen-gst.log"
      tail -n 5 "$OUT/gen-gst.log" | sed 's/^/      /' | tee -a "$SUMMARY"
      # Remove the partial file. Leaving it behind is what made the next
      # attempt believe the stream already existed.
      rm -f "$gst_tmp"
    fi
  else
    info "attempt 1 skipped: v4l2h264enc is not available"
  fi

  # --- attempt 2: libx264 --------------------------------------------------
  if [ -z "$gen_tmp" ] && have ffmpeg; then
    local ff_cmd=(ffmpeg -hide_banner -nostdin -y -loglevel error
                  -f lavfi -i testsrc2=size=1366x768:rate=60 -t 10
                  -c:v libx264 -preset ultrafast -tune zerolatency -g 60 -b:v 8M
                  -f h264 "$ff_tmp")
    {
      printf 'command:'
      printf ' %q' "${ff_cmd[@]}"
      printf '\nfinal output path:    %s\n' "$src"
      printf 'temporary output path: %s\n' "$ff_tmp"
      printf '%s\n' '--- ffmpeg stderr ---'
    } >"$OUT/gen.log"
    info "attempt 2: ${ff_cmd[*]}"
    if "${ff_cmd[@]}" >>"$OUT/gen.log" 2>&1 && [ -s "$ff_tmp" ]; then
      gen_tmp="$ff_tmp"
      method="libx264"
    else
      warn "attempt 2 (libx264) produced no usable stream — see $OUT/gen.log"
      tail -n 10 "$OUT/gen.log" | sed 's/^/      /' | tee -a "$SUMMARY"
      rm -f "$ff_tmp"
    fi
  elif [ -z "$gen_tmp" ]; then
    warn "attempt 2 skipped: ffmpeg is not installed"
  fi

  # --- publish -------------------------------------------------------------
  if [ -z "$gen_tmp" ]; then
    fail "could not generate a test stream"
    fail "no stream at $src — the decode stages below are skipped"
    return 1
  fi

  mv -f "$gen_tmp" "$src"
  bytes=$(stat -c%s "$src" 2>/dev/null || echo 0)
  if [ "$bytes" -gt 0 ]; then
    pass "generated with $method ($bytes bytes) -> $src"
    return 0
  fi

  fail "generated file $src is empty"
  return 1
}

# ---------------------------------------------------------------------------
# --gen-only: produce the stream and stop. Used by the repeatability test.
# ---------------------------------------------------------------------------
if [ "$GEN_ONLY" -eq 1 ]; then
  head1 "Test stream"
  if generate_test_stream "$OUT/test-768p60.h264"; then
    exit 0
  fi
  exit 1
fi

head1 "Host"
info "$(uname -srm)"
info "GStreamer: $(gst-inspect-1.0 --version 2>/dev/null | head -1)"
info "Session: XDG_SESSION_TYPE=${XDG_SESSION_TYPE:-?} WAYLAND_DISPLAY=${WAYLAND_DISPLAY:-?}"
info "$(date -Is)"

head1 "Toolchain"
if have cargo; then
  info "cargo: $(cargo --version 2>/dev/null)"
  info "rustc: $(rustc --version 2>/dev/null)"
else
  warn "cargo missing — install rustup, or copy a prebuilt usm-client"
fi
if command -v usm-client >/dev/null 2>&1; then
  info "usm-client is installed: $(command -v usm-client)"
else
  info "usm-client is not installed yet"
fi

head1 "Device access"
info "$(id)"
for d in /dev/video5 /dev/video4 /dev/media1 /dev/dri/renderD128 /dev/dri/card0; do
  if [ -e "$d" ]; then
    info "$(ls -l "$d")"
  else
    fail "$d is missing"
  fi
done
if [ -r /dev/video5 ] && [ -w /dev/video5 ]; then
  pass "/dev/video5 is readable and writable"
else
  fail "/dev/video5 not accessible — check 'video' group membership"
fi
if [ -r /dev/dri/renderD128 ] && [ -w /dev/dri/renderD128 ]; then
  pass "/dev/dri/renderD128 is readable and writable"
else
  fail "/dev/dri/renderD128 not accessible — check 'render' group membership"
fi

head1 "V4L2 topology"
if have v4l2-ctl; then
  v4l2-ctl --list-devices 2>&1 | tee -a "$SUMMARY"
  echo "--- formats on /dev/video5 ---" | tee -a "$SUMMARY"
  v4l2-ctl -d /dev/video5 --list-formats-ext 2>&1 | tee -a "$SUMMARY"
  echo "--- decoder caps ---" | tee -a "$SUMMARY"
  v4l2-ctl -d /dev/video5 --all 2>&1 | sed -n '1,80p' | tee -a "$SUMMARY"
else
  warn "v4l2-ctl missing (install v4l-utils)"
fi

# A hardware M2M converter would normally appear as another video node with
# mem2mem caps. Report it explicitly instead of guessing.
if have v4l2-ctl; then
  M2M=$(v4l2-ctl --list-devices 2>/dev/null | grep -ciE 'mdp|m2m|mem2mem' || true)
  if [ "$M2M" -gt 0 ]; then
    pass "possible M2M/MDP converter device found — see list above"
  else
    warn "no M2M/MDP converter device listed; the decoder's output format must be converted in software or by the GPU"
  fi
fi

head1 "GStreamer elements"
for e in v4l2slh264dec h264parse appsrc appsink waylandsink videoconvert \
         glupload glcolorconvert glimagesink fpsdisplaysink v4l2convert; do
  if gst-inspect-1.0 "$e" >/dev/null 2>&1; then
    pass "$e"
  else
    warn "$e missing"
  fi
done
if gst-inspect-1.0 v4l2slh264dec 2>/dev/null | grep -q 'device'; then
  info "v4l2slh264dec exposes a 'device' property"
fi
if gst-inspect-1.0 waylandsink 2>/dev/null | grep -q 'DMA_DRM'; then
  pass "waylandsink advertises DMA_DRM (DMA-BUF) input"
else
  warn "waylandsink does not advertise DMA_DRM"
fi

head1 "Wayland DMABUF formats"
if have wayland-info; then
  wayland-info 2>/dev/null | sed -n '/zwp_linux_dmabuf_v1/,/^interface/p' \
    | tee -a "$SUMMARY" | head -60
  if wayland-info 2>/dev/null | grep -qiE 'MT21|MM21'; then
    pass "compositor advertises a MediaTek tiled format — direct DMA-BUF may work"
  else
    warn "compositor does not advertise MT21/MM21 — direct display of MM21 is unlikely"
  fi
else
  warn "wayland-info missing (install wayland-utils)"
fi

head1 "Test stream"
SRC="$OUT/test-768p60.h264"
if ! generate_test_stream "$SRC"; then
  fail "test stream generation failed — the decode tests below are skipped"
fi

if [ -s "$SRC" ]; then
  head1 "Hardware decode only (no display)"
  ELAPSED=$(run_timed hwdecode 30 gst-launch-1.0 -q \
    filesrc location="$SRC" ! h264parse ! v4l2slh264dec \
    ! fpsdisplaysink video-sink=fakesink text-overlay=false sync=false)
  RC=$?
  if [ $RC -eq 0 ]; then
    FPS=$(grep -aoE 'average: [0-9.]+' "$OUT/hwdecode.log" | tail -1 | awk '{print $2}')
    pass "v4l2slh264dec completed in ${ELAPSED}s${FPS:+, average ${FPS} fps}"
    if grep -qiE 'avdec_h264|openh264dec|fallback' "$OUT/hwdecode.log"; then
      fail "log mentions a software decoder — hardware decode did not take over"
    else
      pass "no software decoder in the log"
    fi
    # Report the negotiated output format.
    gst-launch-1.0 -v filesrc location="$SRC" ! h264parse ! v4l2slh264dec \
      ! fakesink num-buffers=30 >"$OUT/caps.log" 2>&1
    grep -aiE 'MM21|MT21|NV12|video/x-raw' "$OUT/caps.log" \
      | head -10 | tee -a "$SUMMARY"
  else
    fail "hardware decode failed (rc=$RC) — see $OUT/hwdecode.log"
    tail -20 "$OUT/hwdecode.log" | tee -a "$SUMMARY"
  fi
fi

if [ "$DISPLAY_TESTS" -eq 1 ] && [ -n "${WAYLAND_DISPLAY:-}" ] && [ -s "$SRC" ]; then
  head1 "Display path A — DMA-BUF passthrough (zero copy)"
  ELAPSED=$(run_timed pathA 12 gst-launch-1.0 -q \
    filesrc location="$SRC" ! h264parse ! v4l2slh264dec \
    ! waylandsink sync=false fullscreen=false)
  if [ $? -eq 0 ]; then
    pass "v4l2slh264dec ! waylandsink worked (${ELAPSED}s)"
  else
    warn "direct DMA-BUF to waylandsink failed (${ELAPSED}s) — see $OUT/pathA.log"
    grep -aiE 'not-negotiated|error|failed' "$OUT/pathA.log" | head -5 | tee -a "$SUMMARY"
  fi

  head1 "Display path B — software conversion"
  ELAPSED=$(run_timed pathB 12 gst-launch-1.0 -q \
    filesrc location="$SRC" ! h264parse ! v4l2slh264dec \
    ! videoconvert ! waylandsink sync=false fullscreen=false)
  if [ $? -eq 0 ]; then
    pass "v4l2slh264dec ! videoconvert ! waylandsink worked (${ELAPSED}s)"
    grep -aoE 'average: [0-9.]+' "$OUT/pathB.log" | tail -1 | tee -a "$SUMMARY"
  else
    fail "software conversion path failed (${ELAPSED}s) — see $OUT/pathB.log"
    grep -aiE 'not-negotiated|error|failed' "$OUT/pathB.log" | head -5 | tee -a "$SUMMARY"
  fi

  head1 "Display path C — GL upload"
  ELAPSED=$(run_timed pathC 12 gst-launch-1.0 -q \
    filesrc location="$SRC" ! h264parse ! v4l2slh264dec \
    ! glupload ! glcolorconvert ! glimagesink sync=false)
  if [ $? -eq 0 ]; then
    pass "GL path worked (${ELAPSED}s)"
  else
    warn "GL path failed (${ELAPSED}s) — see $OUT/pathC.log"
    grep -aiE 'not-negotiated|error|failed' "$OUT/pathC.log" | head -5 | tee -a "$SUMMARY"
  fi
fi

# If the receiver binary is already installed, exercise the real pipeline.
#
# NOTE: this starts a receiver with no sender, so 0 fps here is the expected
# result — it proves the client starts, not that the network works. The
# timeout kills the client, so exit code 124 (timeout) means "ran for the
# whole window without crashing", not "failed". Use tools/usm-loopback-test.sh
# for a receiver test that actually carries a stream.
if command -v usm-client >/dev/null 2>&1; then
  head1 "usm-client startup (no sender — 0 fps is expected)"
  ELAPSED=$(run_timed usmclient 8 usm-client --sink fake --listen 127.0.0.1:47899)
  RC=$?
  if [ "$RC" -eq 0 ] || [ "$RC" -eq 124 ]; then
    if grep -q "listening for video" "$OUT/usmclient.log"; then
      pass "usm-client --sink fake started cleanly and ran for ${ELAPSED}s"
    else
      warn "usm-client started but did not report its listening address"
    fi
    info "0 fps in this stage is expected: the probe starts a receiver with no sender"
    info "run tools/usm-loopback-test.sh for a receiver test that carries a stream"
  else
    fail "usm-client --sink fake failed (rc=$RC) — see $OUT/usmclient.log"
    tail -10 "$OUT/usmclient.log" | tee -a "$SUMMARY"
  fi
fi

head1 "Summary"
info "full log directory: $OUT"
info "decoder caps, negotiated formats and per-path results are above"
info "send $SUMMARY plus the files in $OUT back to the USM host side"
if [ "$FAILURES" -eq 0 ]; then
  info "result: every check passed"
  exit 0
fi
info "result: $FAILURES check(s) failed"
exit 1
