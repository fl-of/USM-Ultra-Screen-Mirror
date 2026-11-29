#!/usr/bin/env bash
# Regression test for the test-stream generation in tools/usm-recv-probe.sh.
#
# It reproduces the situation on the ASUS Chromebook CM1406:
#
#   * v4l2h264enc exists but fails (the MT8189 encoder cannot negotiate the
#     requested format), and
#   * filesink has already created the output file when the pipeline failed.
#
# The old script wrote both attempts to the same path, so the second attempt
# (ffmpeg) found a file that was already there, asked "Overwrite? [y/N]",
# got EOF on stdin and died with:
#
#   File '/tmp/usm-probe/test-768p60.h264' already exists.
#   Overwrite? [y/N] Not overwriting - exiting
#   Error opening output file /tmp/usm-probe/test-768p60.h264.
#
# The stub below reproduces that exactly, so the fix can be verified on a
# machine that has no V4L2 encoder.
#
# Usage: ./tools/test-probe-generation.sh

set -u

HERE="$(cd "$(dirname "$0")" && pwd)"
PROBE="$HERE/usm-recv-probe.sh"
WORK="$(mktemp -d "${TMPDIR:-/tmp}/usm-gen-test.XXXXXX")"
STUB="$WORK/bin"

cleanup() { rm -rf "$WORK"; }
trap cleanup EXIT

mkdir -p "$STUB"

# A stub gst-inspect-1.0 that claims v4l2h264enc exists.
cat > "$STUB/gst-inspect-1.0" <<'EOF'
#!/bin/sh
case "${1:-}" in
  v4l2h264enc) echo "Factory Details: Name v4l2h264enc"; exit 0 ;;
  *) exit 1 ;;
esac
EOF

# A stub gst-launch-1.0 that mimics the Chromebook: it opens (creates) the
# filesink output and then fails, leaving a 0-byte file behind.
cat > "$STUB/gst-launch-1.0" <<'EOF'
#!/bin/sh
# find "location=<file>" and create it, then fail like a broken encoder
for arg in "$@"; do
  case "$arg" in
    location=*)
      out="${arg#location=}"
      : > "$out"
      echo "ERROR: the encoder failed to negotiate the requested format" >&2
      exit 1
      ;;
  esac
done
exit 1
EOF

chmod +x "$STUB/gst-inspect-1.0" "$STUB/gst-launch-1.0"

fails=0
check() {
  if [ "$1" -eq 0 ]; then
    printf 'PASS  %s\n' "$2"
  else
    printf 'FAIL  %s\n' "$2"
    fails=$((fails + 1))
  fi
}

run_gen() {
  # $1 = output directory
  PATH="$STUB:$PATH" TMPDIR="$1" "$PROBE" --gen-only >"$1/run.log" 2>&1
  echo $?
}

echo "== test 1: a failing first attempt must not block the fallback =="
D1="$WORK/case1"
mkdir -p "$D1"
RC=$(run_gen "$D1")
cat "$D1/run.log"
check "$([ "$RC" -eq 0 ] && echo 0 || echo 1)" "generation succeeds despite the broken first attempt"
check "$([ -s "$D1/usm-probe/test-768p60.h264" ] && echo 0 || echo 1)" "the test stream exists and is not empty"

echo
echo "== test 2: no leftover temporary files =="
LEFTOVER=$(find "$D1" -name '.*.tmp' | wc -l)
check "$([ "$LEFTOVER" -eq 0 ] && echo 0 || echo 1)" "no temporary files are left behind (found $LEFTOVER)"

echo
echo "== test 3: ffmpeg was non-interactive =="
check "$(grep -q 'nostdin' "$D1/usm-probe/gen.log" && echo 0 || echo 1)" "ffmpeg was called with -nostdin"
check "$(grep -q -- '-y' "$D1/usm-probe/gen.log" && echo 0 || echo 1)" "ffmpeg was called with -y"
check "$(grep -q 'already exists' "$D1/usm-probe/gen.log" && echo 1 || echo 0)" "ffmpeg did not hit the overwrite prompt"

echo
echo "== test 4: the log names the command and the resolved paths =="
check "$(grep -q '^command:.*ffmpeg' "$D1/usm-probe/gen.log" && echo 0 || echo 1)" "gen.log records the exact ffmpeg command"
check "$(grep -qF "final output path:    $D1/usm-probe/test-768p60.h264" "$D1/usm-probe/gen.log" && echo 0 || echo 1)" "gen.log records the final output path"
check "$(grep -qF "temporary output path: $D1/usm-probe/.ffmpeg-" "$D1/usm-probe/gen.log" && echo 0 || echo 1)" "gen.log records the temporary output path"
check "$(grep -q -- '--- ffmpeg stderr ---' "$D1/usm-probe/gen.log" && echo 0 || echo 1)" "gen.log keeps a section for the ffmpeg stderr"

echo
echo "== test 5: running twice in a row works =="
D2="$WORK/case2"
mkdir -p "$D2"
RC1=$(run_gen "$D2")
RC2=$(run_gen "$D2")
check "$([ "$RC1" -eq 0 ] && echo 0 || echo 1)" "first run succeeds"
check "$([ "$RC2" -eq 0 ] && echo 0 || echo 1)" "second run succeeds"
check "$([ -s "$D2/usm-probe/test-768p60.h264" ] && echo 0 || echo 1)" "the stream is still present after both runs"
check "$([ -f "$D2/usm-probe/test-768p60.h264.previous" ] && echo 0 || echo 1)" "the displaced previous stream was kept, not deleted"

echo
echo "== test 6: the broken first attempt really does leave a file behind =="
# Guard against the regression test itself silently passing: confirm the stub
# creates the file that used to confuse ffmpeg.
STUB_OUT="$WORK/stub-check.h264"
"$STUB/gst-launch-1.0" -q videotestsrc ! filesink location="$STUB_OUT" >/dev/null 2>&1
check "$([ -e "$STUB_OUT" ] && echo 0 || echo 1)" "the stub leaves a 0-byte file, as the Chromebook does"
check "$([ ! -s "$STUB_OUT" ] && echo 0 || echo 1)" "the leftover file is empty"

echo
if [ "$fails" -eq 0 ]; then
  echo "all checks passed"
  exit 0
fi
echo "$fails check(s) failed"
exit 1
