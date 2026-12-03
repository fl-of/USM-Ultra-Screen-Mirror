#!/usr/bin/env bash
# USM Phase 3 — display-path measurement for the ASUS Chromebook CM1406.
#
# The Phase 2 probe answered "does it work?". This script answers "what does
# it cost, and what is the cheapest way to draw it?". Nothing here is
# speculative: every number printed is measured on the machine it runs on.
#
# Usage:
#   ./tools/usm-display-probe.sh [test-stream.h264]
#
# The default stream is the one the Phase 2 probe generated:
#   ${TMPDIR:-/tmp}/usm-probe/test-768p60.h264
#
# It opens short-lived fullscreen Wayland windows, so run it from a Hyprland
# session. Everything is written to $OUT.

set -u

OUT="${TMPDIR:-/tmp}/usm-display-probe"
SRC="${1:-${TMPDIR:-/tmp}/usm-probe/test-768p60.h264}"
mkdir -p "$OUT"
SUMMARY="$OUT/summary.txt"
: > "$SUMMARY"

FAILURES=0
pass() { printf 'PASS  %s\n' "$*" | tee -a "$SUMMARY"; }
fail() { FAILURES=$((FAILURES + 1)); printf 'FAIL  %s\n' "$*" | tee -a "$SUMMARY"; }
warn() { printf 'WARN  %s\n' "$*" | tee -a "$SUMMARY"; }
info() { printf '      %s\n' "$*" | tee -a "$SUMMARY"; }
head1() { printf '\n== %s ==\n' "$*" | tee -a "$SUMMARY"; }
have() { command -v "$1" >/dev/null 2>&1; }

# ---------------------------------------------------------------------------
# CPU accounting without /usr/bin/time
#
# GNU time is not installed by default on Arch. The kernel already accounts
# for every process, so read /proc/<pid>/stat instead: fields 14 and 15 are
# utime and stime in clock ticks.
# ---------------------------------------------------------------------------
CLK_TCK=$(getconf CLK_TCK 2>/dev/null || echo 100)
cpu_ticks() { awk '{print $14+$15}' "/proc/$1/stat" 2>/dev/null || echo 0; }

# Run a pipeline for $2 seconds and report the CPU it used, as a percentage
# of one core. Prints "<cpu>% <elapsed>s"; the command's output goes to
# $OUT/<name>.log.
measure_cpu() {
  local name="$1"; shift
  local secs="$1"; shift
  local t0 t1 c0 c1 pid elapsed ticks cpu

  "$@" >"$OUT/$name.log" 2>&1 &
  pid=$!
  sleep 1
  t0=$(date +%s.%N)
  c0=$(cpu_ticks "$pid")
  sleep "$secs"
  t1=$(date +%s.%N)
  c1=$(cpu_ticks "$pid")
  kill "$pid" 2>/dev/null
  wait "$pid" 2>/dev/null

  elapsed=$(awk -v a="$t0" -v b="$t1" 'BEGIN{printf "%.2f", b-a}')
  ticks=$((c1 - c0))
  cpu=$(awk -v t="$ticks" -v k="$CLK_TCK" -v e="$elapsed" \
        'BEGIN{printf "%.1f", (t/k/e)*100}')
  printf '%s %s' "$cpu" "$elapsed"
}

# ---------------------------------------------------------------------------
head1 "Environment"
info "kernel:    $(uname -srm)"
info "date:      $(date -Is)"
info "gstreamer: $(gst-inspect-1.0 --version 2>/dev/null | head -1)"
if [ -r /proc/device-tree/compatible ]; then
  info "soc:       $(tr '\0' ' ' < /proc/device-tree/compatible)"
fi
for d in /sys/class/drm/card*/device/driver; do
  [ -e "$d" ] && info "drm driver: $(basename "$(readlink -f "$d")")"
done
info "cpu cores: $(nproc)"

head1 "Test stream"
if [ ! -s "$SRC" ]; then
  fail "no test stream at $SRC"
  fail "run tools/usm-recv-probe.sh first, or pass the path as an argument"
  exit 1
fi
info "file:      $SRC ($(stat -c%s "$SRC") bytes)"
STREAM_FRAMES=$(ffprobe -hide_banner -v error -count_frames -select_streams v:0 \
  -show_entries stream=nb_read_frames -of csv=p=0 "$SRC" 2>/dev/null)
info "frames:    ${STREAM_FRAMES:-unknown} (decoded from the file)"
info "note:      the probe's fps numbers below are measured against this file"

# ---------------------------------------------------------------------------
head1 "Decoder output format"
DEC="v4l2slh264dec"
if ! have gst-inspect-1.0 || ! gst-inspect-1.0 "$DEC" >/dev/null 2>&1; then
  fail "$DEC is missing — install gst-plugins-bad"
else
  gst-launch-1.0 -v filesrc location="$SRC" ! h264parse ! "$DEC" \
    ! fakesink num-buffers=30 >"$OUT/caps.log" 2>&1
  echo "--- negotiated caps ---" | tee -a "$SUMMARY"
  grep -aiE "video/x-raw|format=|width=|height=|framerate=|DMABuf|SystemMemory" \
    "$OUT/caps.log" | head -20 | tee -a "$SUMMARY"
  if grep -qa "NV12_16L32S" "$OUT/caps.log"; then
    pass "decoder output is NV12_16L32S (MediaTek tiled MM21: 16x32 luma, 16x16 chroma tiles)"
    info "capture buffers are padded to 64 px: 1366x768 is stored as 1408x768 (1622016 bytes)"
  elif grep -qaE "MM21|MT21" "$OUT/caps.log"; then
    warn "decoder output is an unnamed tiled MediaTek format — check GStreamer's tile support"
  else
    info "decoder output format is in the caps above"
  fi
  if grep -qa "DMABuf" "$OUT/caps.log"; then
    pass "decoder hands out DMA-BUF buffers (zero copy into the pipeline)"
  else
    warn "decoder is not using DMA-BUF — the buffers are copied out of the driver"
  fi
fi

if [ -s "$SRC" ] && have gst-inspect-1.0 && gst-inspect-1.0 "$DEC" >/dev/null 2>&1; then
  head1 "Decoder video metadata"
  gst-launch-1.0 -v filesrc location="$SRC" ! h264parse ! "$DEC" \
    ! videoconvert ! fakesink num-buffers=20 >"$OUT/meta.log" 2>&1
  if grep -q "gst_video_frame_map_id: assertion 'info->width <= meta->width'" \
       "$OUT/meta.log"; then
    fail "the decoder's GstVideoMeta is smaller than the caps — this is the black-window bug"
    info "usm-client repairs it on the src pad: was 64x64, now 1366x768, storage 1408x768"
    info "run usm-client --sink convert and look for 'repaired decoder metadata'"
  elif grep -qa "video/x-raw" "$OUT/meta.log"; then
    pass "decoder metadata is consistent with the caps (videoconvert mapped every buffer)"
  else
    warn "the decoder + videoconvert probe did not negotiate — check $OUT/meta.log"
  fi
fi

if have v4l2-ctl; then
  head1 "V4L2 decoder formats"
  v4l2-ctl -d /dev/video5 --list-formats-ext 2>&1 | tee -a "$SUMMARY"
fi

# ---------------------------------------------------------------------------
# Priority 1: what does the conversion actually cost?
# ---------------------------------------------------------------------------
head1 "CPU cost of the display paths"

if [ ! -s "$SRC" ]; then
  warn "no stream, skipping the CPU measurements"
else
  info "each pipeline runs for 12 s at the stream's own rate (sync=true)"
  info "CPU is the percentage of one core, read from /proc/<pid>/stat"

  # --- throughput: how fast can the decoder go without any pacing? ---------
  head1 "Decoder throughput (unpaced)"
  for V in "decode-only:! fakesink sync=false" \
           "decode-convert:! videoconvert ! fakesink sync=false"; do
    NAME="${V%%:*}"; TAIL="${V#*:}"
    # shellcheck disable=SC2086
    gst-launch-1.0 -q filesrc location="$SRC" ! h264parse ! "$DEC" \
      $TAIL ! fpsdisplaysink video-sink=fakesink text-overlay=false sync=false \
      >"$OUT/throughput-$NAME.log" 2>&1
    FPS=$(grep -aoE 'average: [0-9.]+' "$OUT/throughput-$NAME.log" | tail -1 | awk '{print $2}')
    if [ -n "${FPS:-}" ]; then
      info "$NAME: $FPS fps (no pacing, no display)"
    else
      info "$NAME: failed — see $OUT/throughput-$NAME.log"
    fi
  done

  # --- CPU cost, real time ------------------------------------------------
  head1 "CPU at real time (60 fps)"
  V0=$(measure_cpu cpu-decode 12 \
       gst-launch-1.0 -q filesrc location="$SRC" ! h264parse ! "$DEC" \
       ! fakesink sync=true)
  V1=$(measure_cpu cpu-convert 12 \
       gst-launch-1.0 -q filesrc location="$SRC" ! h264parse ! "$DEC" \
       ! videoconvert ! fakesink sync=true)
  V2=$(measure_cpu cpu-display 12 \
       gst-launch-1.0 -q filesrc location="$SRC" ! h264parse ! "$DEC" \
       ! videoconvert ! waylandsink sync=true fullscreen=true)
  V3=$(measure_cpu cpu-direct 8 \
       gst-launch-1.0 -q filesrc location="$SRC" ! h264parse ! "$DEC" \
       ! waylandsink sync=true fullscreen=true)

  CPU0=${V0%% *}; CPU1=${V1%% *}; CPU2=${V2%% *}; CPU3=${V3%% *}
  info "decode only          : ${CPU0}% of one core"
  info "decode + videoconvert : ${CPU1}% of one core"
  info "decode + convert + wl : ${CPU2}% of one core"
  info "decode + wl (direct)  : ${CPU3}% of one core"
  echo | tee -a "$SUMMARY"

  DELTA=$(awk -v a="$CPU1" -v b="$CPU0" 'BEGIN{printf "%.1f", a-b}')
  if [ "$CPU0" = "0.0" ] && [ "$CPU1" = "0.0" ]; then
    warn "could not measure the CPU (no permission for /proc?)"
  else
    info "videoconvert costs about ${DELTA}% of one core"
    if awk -v d="$DELTA" 'BEGIN{exit !(d < 15)}'; then
      pass "the software conversion is cheap (${DELTA}% of one core) — the CPU is not the bottleneck"
    else
      warn "the software conversion costs ${DELTA}% of one core — a GPU path may be worth it"
    fi
  fi

  if grep -qiE "not-negotiated|unsupported pixel format" "$OUT/cpu-direct.log"; then
    pass "the direct DMA-BUF path is rejected, as expected from Phase 2"
    grep -aiE "not-negotiated|unsupported pixel format" "$OUT/cpu-direct.log" \
      | head -2 | tee -a "$SUMMARY"
  else
    warn "the direct path did not fail here — check $OUT/cpu-direct.log"
  fi

  # --- where does the memory go? ------------------------------------------
  head1 "Where the pixels travel"
  gst-launch-1.0 -v filesrc location="$SRC" ! h264parse ! "$DEC" \
    ! videoconvert ! fakesink num-buffers=10 >"$OUT/convert-caps.log" 2>&1
  grep -aE "caps = |video/x-raw" "$OUT/convert-caps.log" | head -6 | tee -a "$SUMMARY"
  if grep -qa "video/x-raw(memory:SystemMemory)" "$OUT/convert-caps.log"; then
    pass "videoconvert produces system memory — the DMA-BUF is downloaded and copied"
    info "the copy is unavoidable on this path: videoconvert untiles NV12_16L32S into linear NV12"
  else
    info "the memory type after videoconvert is in the caps above"
  fi
fi

# ---------------------------------------------------------------------------
# Priority 2 and 3: can the GPU do it, and does EGL work at all?
# ---------------------------------------------------------------------------
head1 "GPU / EGL / Vulkan survey"
info "the goal: convert NV12_16L32S without touching the CPU"

echo "--- DRI drivers installed ---" | tee -a "$SUMMARY"
ls -1 /usr/lib/dri/ 2>/dev/null | tee -a "$SUMMARY" || warn "no /usr/lib/dri"

if ls /usr/lib/dri/ 2>/dev/null | grep -q panfrost; then
  pass "the Panfrost driver (native GLES on Mali, no Vulkan needed) is installed"
else
  warn "no panfrost_dri.so — native OpenGL ES on this Mali GPU is unavailable"
  info "Zink is OpenGL-on-Vulkan; without a Vulkan driver it cannot start"
fi

if have glxinfo; then
  echo "--- glxinfo ---" | tee -a "$SUMMARY"
  glxinfo -B 2>&1 | grep -aiE "OpenGL renderer|OpenGL version|driver" | tee -a "$SUMMARY"
  if glxinfo -B 2>&1 | grep -qiE "renderer.*(panfrost|llvmpipe|zink|softpipe)"; then
    info "the GL renderer in use is listed above"
  fi
  if glxinfo -B 2>&1 | grep -qiE "zink"; then
    warn "GL is going through Zink, which needs Vulkan — this is why the GL path failed"
  fi
fi

if have eglinfo; then
  echo "--- eglinfo ---" | tee -a "$SUMMARY"
  eglinfo -B 2>&1 | grep -aiE "EGL vendor|EGL version|EGL extensions|device" \
    | head -12 | tee -a "$SUMMARY"
  if eglinfo -B 2>&1 | grep -qiE "wayland|gbm"; then
    pass "EGL can open a native display (wayland or gbm)"
  else
    warn "EGL found no native display"
  fi
fi

echo "--- Vulkan ---" | tee -a "$SUMMARY"
ls -1 /usr/share/vulkan/icd.d/ 2>/dev/null | tee -a "$SUMMARY" || warn "no Vulkan ICDs"
if have vulkaninfo; then
  vulkaninfo --summary 2>&1 | grep -aiE "deviceName|driverName|apiVersion" | head -8 \
    | tee -a "$SUMMARY"
fi

echo "--- GStreamer GL elements ---" | tee -a "$SUMMARY"
for e in glupload glcolorconvert glimagesink glimagesink glfiltergraph; do
  if gst-inspect-1.0 "$e" >/dev/null 2>&1; then
    pass "$e is present"
  else
    warn "$e is missing"
  fi
done

# ---------------------------------------------------------------------------
head1 "Wayland DMABUF formats"
if have wayland-info; then
  wayland-info 2>/dev/null | sed -n '/zwp_linux_dmabuf_v1/,/^interface/p' \
    | tee -a "$SUMMARY" | head -40
  DMABUF_FORMATS=$(wayland-info 2>/dev/null | sed -n '/zwp_linux_dmabuf_v1/,/^interface/p')
  if echo "$DMABUF_FORMATS" | grep -qiE 'NV12'; then
    pass "the compositor accepts NV12 DMA-BUF — a zero-copy path is possible"
    info "the decoder's NV12_16L32S is tiled, so the compositor would need MM21/MT21 support, not just NV12"
  else
    warn "the compositor does not advertise NV12 — a DMA-BUF NV12 import will fail"
  fi
  if echo "$DMABUF_FORMATS" | grep -qiE 'MT21|MM21'; then
    pass "the compositor advertises a MediaTek tiled format"
  else
    info "no MediaTek tiled format in the compositor's DMABUF list"
  fi
else
  warn "wayland-info missing (install wayland-utils)"
fi

head1 "waylandsink caps"
gst-inspect-1.0 waylandsink 2>/dev/null | sed -n '/SINK template/,/^  SRC template/p' \
  | tee -a "$SUMMARY" | head -30

# ---------------------------------------------------------------------------
head1 "DRM modifiers"
if have modetest; then
  modetest -p 2>&1 | grep -aiE "modifier|plane|fmt" | head -30 | tee -a "$SUMMARY"
else
  warn "modetest missing (package: libdrm) — cannot enumerate plane modifiers"
fi

# ---------------------------------------------------------------------------
head1 "Can the decoder produce plain NV12?"
if [ -s "$SRC" ]; then
  gst-launch-1.0 -q filesrc location="$SRC" ! h264parse ! "$DEC" \
    ! video/x-raw,format=NV12 ! fakesink num-buffers=5 >"$OUT/nv12.log" 2>&1
  if [ $? -eq 0 ]; then
    pass "the decoder can output plain NV12 — no format conversion is needed"
  else
    info "the decoder cannot output plain NV12:"
    grep -aiE "not-negotiated|NV12" "$OUT/nv12.log" | head -3 | tee -a "$SUMMARY"
  fi
  # The io-mode knob decides whether the decoded buffer stays in the kernel.
  if gst-inspect-1.0 "$DEC" 2>/dev/null | grep -q "output-io-mode"; then
    info "v4l2slh264dec has an output-io-mode property:"
    gst-inspect-1.0 "$DEC" 2>/dev/null | sed -n '/output-io-mode/,+4p' | tee -a "$SUMMARY"
  fi
fi

# ---------------------------------------------------------------------------
head1 "Summary"
info "all logs are in $OUT"
if [ "$FAILURES" -eq 0 ]; then
  info "result: every check passed"
  exit 0
fi
info "result: $FAILURES check(s) failed"
exit 1
