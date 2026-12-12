# USM — Performance

All numbers below were measured on the actual hardware unless marked
*projected*. The sender figures come from the Lenovo; the receiver figures
come from the Chromebook.

The most recent investigation separates **real PipeWire capture** from the
**synthetic test source**. They are not interchangeable: the synthetic source
is a constant-rate 60 fps generator, while the portal/compositor path is
event-driven and variable-rate. See §3.1 and §9.

---

## 1. Summary

| Metric | Target | Measured | Status |
|---|---|---|---|
| Encoder | H.264 hardware | VCE via `h264_vaapi` and `vah264enc` | ✅ confirmed |
| Encoder throughput 768p60 | > 60 fps | 93 fps (FFmpeg) / 65 fps (GStreamer pipeline) | ✅ |
| Encoder throughput 1080p60 | > 60 fps | 52 fps (FFmpeg) | ⚠️ marginal, not the default |
| Capture path | DMA-BUF, no copy | `video/x-raw(memory:DMABuf)`, drm-format AR24 | ✅ confirmed |
| Colour conversion | GPU | `vapostproc` (VA video processor) | ✅ confirmed |
| Sender CPU | < 25% of one core | 22.6% of one core including test-pattern generation | ✅ |
| Synthetic capture | 60 fps constant | 60 fps constant | ✅ reference, not representative |
| Real capture rate | 60 fps | **~32 fps average, variable** (portal + compositor limit) | ❌ see §4 |
| Video bitrate | 8 Mbit/s | 7.94–8.07 Mbit/s | ✅ |
| Receiver decode | hardware | `v4l2slh264dec` / MT8189, no software fallback | ✅ confirmed |
| Receiver display | zero copy if possible | `videoconvert ! waylandsink`; direct DMA-BUF refused by `waylandsink` | ✅ see §6a |
| Receive path (software decoder) | lossless | 60.1 fps pushed → 60.1 fps decoded | ✅ |
| Packet loss handling | drop + resync | incomplete frames dropped, extra IDRs requested and produced | ✅ |
| Glass-to-glass | < 50 ms | not yet measurable (needs both machines) | ⏳ |

---

## 2. Sender: encode throughput

### FFmpeg reference (`h264_vaapi`, `testsrc` source, includes source generation)

| Mode | Result | Realtime |
|---|---|---|
| 1366×768@60 | ~93 fps | 1.55× |
| 1920×1080@60 | ~52 fps | 0.87× |

### GStreamer production path

```
videotestsrc ! video/x-raw,I420,1366x768,60/1 ! vapostproc !
video/x-raw,NV12 ! vah264enc bitrate=8000 key-int-max=60 rate-control=cbr !
h264parse ! fakesink
```

360 frames (6 s of video): **5.56 s wall, 1.31 s user, 0.17 s sys**.

Repeating the same work with the RGB source the portal actually delivers
(`RGBx`) gives the same result (5.89 s), so the colour conversion is not the
bottleneck.

`usm-host --test-source` (the full application: encode, packetise, UDP send)
for 6 s: **1.12 s user + 0.24 s sys = 22.6% of one core**. The equivalent
`gst-launch` pipeline uses 26.6% of one core, so the application adds no
measurable CPU of its own. In production the `videotestsrc` pattern
generation disappears, so the real sender cost is much lower than these
numbers.

---

## 3. Sender: capture

Measured with the portal, DMA-BUF negotiated:

```
capture is video/x-raw(memory:DMABuf), drm-format=(string)AR24,
format=(string)DMA_DRM, width=1366, height=768
```

The sender now instruments each pad instead of printing three totals. For
every stage it records buffers/s, inter-arrival time (avg/min/max), the gap
between buffer PTS values, PTS moving backwards, and gaps longer than 50 ms:

| Stage | Meaning |
|---|---|
| `raw` | buffers leaving `pipewiresrc` (real capture or `--test-source`) |
| `conv-in` / `conv-out` | buffers entering and leaving `vapostproc` |
| `enc-in` / `enc-out` | buffers entering and leaving `vah264enc` |
| `pulled` | encoded access units pulled from the appsink |
| `queue N/M` | pre-encoder queue depth and limit |
| `queue-drops≈` | `raw - conv-in`, the input frames dropped before encoding |
| `timing` | capture-only: wall arrival vs native PTS, drift span, duration, flags, memory |

The old build printed `raw`, `captured` and `encoded` totals that were always
equal. That equality only proved nothing was dropped inside a pipeline whose
appsink used `drop=true`; it could not see frames the sink itself removed, and
it hid the interval between frames completely. Equal totals are *not* evidence
that capture is smooth.

`--capture-only --stats-interval 1` runs this probe with no encoder, for both
the desktop and the synthetic source, and is the first command to run when
the real stream stutters.

### 3.1 Why `--test-source` is smooth and the real desktop is not

`--test-source` is a constant-rate 60 fps generator with perfectly regular
timestamps. A real PipeWire screen capture is **event-driven and
variable-rate**: the source advertises `framerate=0/1` and a high
`max-framerate`, and produces a buffer when the compositor produces a frame.
On an idle desktop that is legitimately very few frames; while dragging a
window it can burst, then pause. The receiver cannot invent frames that were
never captured.

Four sender-side effects turned that irregularity into stalls and broken
pictures:

1. **`appsink drop=true` removed encoded frames silently.** H.264 is
   predictive. Dropping one encoded P-frame breaks every following frame until
   an IDR, but the receiver saw contiguous frame ids and therefore never sent
   a keyframe request. This alone can turn a brief encoder hiccup into a
   multi-second corrupted picture.
2. **UDP send ran on the capture thread.** A full socket or a slow send
   blocked the pull loop, which made the appsink drop more encoded frames.
3. **Encoder rate control was sized for 30 fps.** With `0/1` input the VA-API
   base encoder assumes 30 fps and passes `0/0` to the driver, so the CBR
   frame budget did not match a 60 fps or bursty source.
4. **DMA-BUF import/sync can stall** on the first frames or when the
   compositor reallocates buffers. It shows up as a long `raw` inter-arrival
   gap followed by a burst, not as a low encoder rate.

The current sender addresses the first three directly:

- the encoded appsink never drops (`drop=false`); backpressure is absorbed by
  a bounded leaky queue **before** the encoder, where dropping an input frame
  is reference-safe;
- a dedicated sender thread drains a latest-frame outbox, so the capture loop
  never performs socket I/O;
- any encoded frame that is still replaced in the outbox triggers a
  downstream force-key-unit event and gates predictive frames until the IDR
  arrives;
- `--encoder-framerate` lets the operator advertise the real rate to the
  rate controller without forcing a `videorate` element into the capture
  path.

What remains is whether PipeWire itself delivers regular frames. That is what
the `raw` line measures. If `raw` is low with large `dt`/`gaps` on the real
desktop but 60 fps on `--test-source`, the bottleneck is the compositor or
portal, not the encoder or the network.

---

## 4. The 32 fps capture ceiling

The first measurement of the portal was an average of **32.2 fps** over an
active desktop (inter-frame 9.7–47.4 ms). That is an average, not a promise:
an idle desktop can be far below it and a burst can temporarily exceed it.
The portal paces itself with

```
delay = clamp(1000/framerate - frame_took - 1, 6, 1000)
```

so the cycle is `copy_time + at least 6 ms`. The compositor's screencopy
takes 10–24 ms (one or two 89.5 Hz refreshes), which puts the floor at
17–30 ms per frame, i.e. 33–58 fps. The portal trace shows the missed
deadline directly:

```
[TRACE] [screencopy] set fps 120, frame took 10.61ms, ms till next refresh -2.28
[TRACE] [screencopy] set fps 120, frame took 22.38ms, ms till next refresh -14.05
```

The portal targets 120 fps; the compositor cannot deliver it.

### Options

| Option | Effect | Cost |
|---|---|---|
| Accept 32 fps | smooth enough for desktop use, latency is actually *lower* | misses the 60 fps target |
| `screencopy:max_fps` in the portal config | only lowers the cap | no gain |
| Direct `zwlr_screencopy` client in Rust | removes the portal's 6 ms floor and the PipeWire hop | new capture backend, ~400 lines, deviates from the "PipeWire" requirement |
| Reduce capture resolution | the copy is vsync-bound, not pixel-bound | little gain |

Decision for v1: keep the portal/PipeWire path (it is what the specification
asks for, it is zero-copy, and it is the only path that works with every
compositor). Document 32 fps as the measured ceiling of the current capture
stack. Implement the direct `zwlr_screencopy` backend as an optional
alternative in Phase 6 if 60 fps proves necessary.

---

## 5. Network

Measured link parameters:

| | Lenovo | Chromebook |
|---|---|---|
| Band | 2.4 GHz, channel 1 | 2.4 GHz, channel 1 |
| Signal | −65 dBm | −43 dBm |
| PHY rate | 72.2 Mbit/s | 144.4 Mbit/s |

A 5 GHz SSID (`Livebox-A4A0_EX`, channel 36) is visible from the Lenovo with
67% signal. **Both machines should move to 5 GHz** before latency
measurements: 2.4 GHz channel 1 is crowded and the Lenovo's 72 Mbit/s PHY
rate has less headroom for IDR bursts.

Required bandwidth is 8 Mbit/s plus 3% protocol overhead, about 40% of the
Lenovo's current PHY rate and 18% of the Chromebook's. Headroom is
comfortable; jitter is the risk on 2.4 GHz.

### Transport, measured over loopback

| Test | Result |
|---|---|
| Sender → UDP → reassembler, 60 fps at 8 Mbit/s | 60.0 fps pushed, 0 frames lost, 0 late, 0 malformed |
| Same, decoded (`h264parse` → `openh264dec`) | 60.1 fps pushed, **60.1 fps decoded** |
| 2 % packet loss + 1 % reordering through `tools/usm-lossy-proxy.py` | incomplete frames dropped as designed, gaps detected, keyframes requested, sender answered with extra IDRs (3–4 per 2 s instead of the 2 the GOP produces) |
| Protocol unit tests | 9/9 |
| Lossy UDP loopback integration test | pass |

The loss test is the important one: it proves the recovery path works, not
just the happy path. With 2 % loss roughly one frame in seven is
incomplete, and the sender's IDR rate rises exactly as needed to resync.

The reworked sender was also replayed end to end on the Chromebook with
`--source-file` (1280×768@60, hardware decode into `--sink fake`): steady
60.0 fps received, decoded, submitted and rendered, 0 lost/late/duplicate/
malformed, `appsrc` depth 0, frame gap 16.7/16.1/17.2 ms (avg/min/max), and
transport 0.2 ms (max 0.6 ms). This does not exercise the Lenovo portal or
encoder; it validates the transport, reassembly, file pacing and receiver
instrumentation.

### What packet loss costs, and why

A dropped frame does not only remove one picture. H.264 is predictive: the
next frame references the missing one, so the decoder cannot produce anything
until an IDR arrives. The decoded rate therefore collapses far faster than
the frame loss rate:

| Packet loss | Frames pushed | Frames decoded |
|---|---|---|
| 0 % | 60 fps | 60 fps |
| 0.1 % | 58 fps | 32–55 fps |
| 2 % | 42 fps | 5–15 fps |

Two things limit the damage:

- The receiver detects the gap and asks for an IDR immediately.
- `--keyframe-interval-ms` (default 250) bounds how often it may ask. Lowering
  it to 150 ms raised the decoded rate at 2 % loss from 5 fps to 13 fps, at
  the cost of an extra ~100 kB IDR per request.

A clean local network does not lose packets at all; this behaviour only
matters on a congested or badly shielded link. It is the reason the protocol
carries the keyframe-request message at all.


---

## 6. Latency budget

| Stage | Measured / projected |
|---|---|
| Compositor → PipeWire buffer | projected 5–11 ms (one vsync + copy) |
| `vapostproc` + `vah264enc` | projected 5–10 ms (GPU, measured at 1.55× realtime) |
| Packetise + Wi-Fi | **measured 0.8 ms average on loopback** (min 0.2, max 4–30 ms) |
| Reassemble + `h264parse` | projected < 1 ms |
| `v4l2slh264dec` | projected 4–10 ms |
| Present | projected 5–15 ms |
| **Total** | **projected 21–53 ms** |

The capture *rate* of 32 fps adds an average of 15 ms of waiting for the next
frame to be produced. That is a property of the capture stage, not of the
transport, and it is the main argument for the direct screencopy backend.

### Measuring glass-to-glass

Two complementary methods:

1. **Optical (ground truth).** The sender renders a binary clock and a frame
   counter into the picture; a phone at 240 fps films both the sender screen
   and the receiver screen. The difference in the displayed counter is the
   true end-to-end latency, including display scanout. This is the only
   method that measures what the user actually sees.
2. **In-band (network only).** Every frame carries the sender's wall-clock
   time in the protocol header (`timestamp_us`). The receiver subtracts it
   from its arrival time and reports the transport latency. This excludes
   capture, encode, decode and display, and is only comparable if both
   clocks are synchronised (NTP/chrony on the same LAN is good enough for a
   few milliseconds).

Method 1 is the acceptance test; method 2 is the diagnostic. The in-band
measurement is implemented: the receiver prints
`transport X ms (min Y, max Z)` in its statistics line.

---

## 6a. Receiver: the display path (Phase 2 results)

Measured on the ASUS Chromebook CM1406 (MT8189).

### Decoder

| Metric | Result |
|---|---|
| Decoder | `/dev/video5`, `mtk-vcodec-dec`, driven by `v4l2slh264dec` |
| Software fallback | none — no `avdec_h264` / `openh264dec` in the pipeline |
| Decode speed | a 1366×768@60 stream (600 frames) decoded in **1.11 s** ≈ 9× real time |
| Output format | `NV12_16L32S` |
| Layout | **tiled MM21**: 16×32 luma tiles, 16×16 chroma tiles, tile-major; driver pads the 1366×768 picture to 1408×768, so one frame is 1 622 016 bytes |
| Memory | DMA-BUF |

`NV12_16L32S` is GStreamer's name for MediaTek's tiled MM21 layout, not a
linear format with an alignment suffix. The driver allocates capture buffers
from the coded size rounded up to 64 pixels, so the real storage is 1408×768
for a 1366×768 stream even though the caps and the visible picture stay
1366×768. `videoconvert` implements the tiling rules and repacks the frame
without any custom code.

The receiver also repairs the decoder's stale `GstVideoMeta` (64×64 while the
picture is 1366×768) on the decoder's src pad; see
[architecture.md §5.1](architecture.md).

### Why the zero-copy path is not available as it stands

`waylandsink` advertises DMA-BUF input **only** as

```
video/x-raw(memory:DMABuf), format=DMA_DRM
```

`DMA_DRM` is a placeholder: the real DRM format and the plane modifier ride
along with the buffer. The decoder emits `NV12_16L32S`, which is neither
`DMA_DRM` nor one of the plain formats the sink accepts, so the hand-off is
refused with *Unsupported pixel format*. This is a **caps-level** mismatch,
not a tiling problem.

### Conversion cost

Measured on the Lenovo (2 cores, A9-9420) with `videotestsrc !
NV12_16L32S ! videoconvert ! fakesink sync=true` at 60 fps, CPU read from
`/proc/<pid>/stat`:

| Stage | CPU (one core) |
|---|---|
| Full `NV12_16L32S → NV12` repack at 1366×768@60 | **1.2 %** |
| Whole receive chain, software decoder, 60 fps | 19.8 % |

The repack is a tile-aware copy from tiled MM21 into linear NV12 — 1.5–1.6 MB
per frame, about 95 MB/s — not a colour-space conversion.
`tools/usm-display-probe.sh` repeats both measurements on the Chromebook and
adds the display stage.

### GPU paths

| Path | Status |
|---|---|
| Zink (OpenGL on Vulkan) | **blocked** — `VK_ERROR_INCOMPATIBLE_DRIVER`, no Vulkan ICD |
| Panfrost (native GLES on Mali-G57) | unknown — `panfrost_dri.so` was not confirmed present |
| V4L2 M2M / MDP converter | **unavailable** — no such device on this kernel |

Vulkan is *not* required for a GL path: Panfrost provides OpenGL ES
directly. The next check is therefore `ls /usr/lib/dri/panfrost_dri.so` and
`MESA_LOADER_DRIVER_OVERRIDE=panfrost glxinfo -B`, not installing Vulkan.

### Chosen architecture

```
appsrc → h264parse → v4l2slh264dec → videoconvert → waylandsink
```

`usm-client --sink convert`. The zero-copy variant stays a documented
optimisation for phase 6: it would need a caps-relabelling element that
attaches `DRM_FORMAT_NV12` plus a modifier, a compositor that advertises NV12
in `zwp_linux_dmabuf_v1`, and a stride the compositor agrees with. All three
are unverified, so they are measured, not assumed.

---


---

## 7. Memory

| Component | Expected |
|---|---|
| `usm-host` | < 40 MiB RSS (PipeWire, GStreamer, VA) |
| `usm-client` | < 60 MiB RSS (GStreamer, V4L2 buffers, decoder) |
| Protocol state | one frame buffer + one spare (≈ 2 × 200 kB) |
| Socket buffers | 4 MiB send (host), 8 MiB receive (client) **requested** |

The effective socket buffers are much smaller on a stock kernel. Both
binaries ask for more than `net.core.wmem_max`/`rmem_max` allow, and Linux
silently clamps the request. Measured on this Chromebook:

```
net.core.rmem_max = 212992
setsockopt(SO_RCVBUF, 8 MiB) -> 425984 bytes (416 KiB)
setsockopt(SO_SNDBUF, 4 MiB) -> 425984 bytes (416 KiB)
```

At 8 Mbit/s that is tens of milliseconds of queueing, not seconds. Both
programs now print the effective size at startup. Raising the sysctls is a
system-wide change and is not required for the mirror to work; it only gives
the transport more slack during an IDR burst.

---

## 8. Reproducing the measurements

```sh
# encoder throughput
gst-launch-1.0 -q videotestsrc num-buffers=360 ! \
  video/x-raw,width=1366,height=768,framerate=60/1 ! vapostproc ! \
  video/x-raw,format=NV12 ! vah264enc bitrate=8000 key-int-max=60 \
  rate-control=cbr ! h264parse ! fakesink sync=false

# CPU of the whole sender
time usm-host --test-source --peer 127.0.0.1:47800

# capture rate alone, real desktop vs synthetic
usm-host --capture-only --stats-interval 1
usm-host --capture-only --test-source --stats-interval 1

# replay a recorded stream without a portal or encoder
usm-host --source-file stream.h264 --peer <chromebook-ip>

# datagram flow
python3 tools/usm-sink.py 47801 10

# loss and reordering in front of a receiver
python3 tools/usm-lossy-proxy.py --listen 127.0.0.1:47802 \
    --target 127.0.0.1:47803 --loss 0.02 --reorder 0.01

# portal internals (verbose trace)
kill $(pgrep -f xdg-desktop-portal-hyprland)
setsid /usr/lib/xdg-desktop-portal-hyprland -v > /tmp/portal.log 2>&1 &
```

---

## 9. Diagnosing the real-capture stutter

The synthetic source and the real desktop must be measured separately; only
the real one exercises PipeWire, the portal and the compositor.

On the **Lenovo**, with the Chromebook receiver running (or without, for the
capture-only runs). Run these in order; the capture-only probes have no
encoder, no network and no application pull loop, so they measure the source
alone.

```sh
# 1. Synthetic reference: no portal, no encoder.
#    Expect raw 60.0 fps and a near-zero drift span.
usm-host --capture-only --test-source --stats-interval 1 \
  --trace-buffers 5 2>&1 | tee /tmp/usm-capture-test.log

# 2. Real desktop with the default do-timestamp=true. This is the same
#    measurement as before: raw is the app-visible dequeue rate.
usm-host --capture-only --stats-interval 1 --trace-buffers 20 2>&1 | \
  tee /tmp/usm-capture-real.log

# 3. Real desktop with PipeWire's own PTS. Compare `arr` (wall clock) with
#    `pts` (source timestamps) and the drift span. This is the test that
#    separates a bursty dequeue from a bursty source.
usm-host --capture-only --native-timestamps --stats-interval 1 \
  --trace-buffers 40 2>&1 | tee /tmp/usm-capture-native.log

# 4. Cap portal production at 60 fps through the source's max-framerate.
usm-host --capture-only --native-timestamps --request-framerate 60 \
  --stats-interval 1 2>&1 | tee /tmp/usm-capture-fps60.log

# 5. Rule out DMA-BUF import/sync: same capture over shared memory.
usm-host --capture-only --native-timestamps --no-dmabuf --stats-interval 1 \
  2>&1 | tee /tmp/usm-capture-shm.log

# 6. Fill compositor idle gaps: pipewiresrc repeats its last buffer with a
#    fresh PTS when no new frame arrives within keepalive-time. The repeat
#    keeps the original memory, so the `memory` field must stay `dmabuf`.
#    16 ms is deliberately aggressive for diagnosis: it will also duplicate
#    the normal 22.3 ms production gaps. Use 50-100 ms to fill only the long
#    idle gaps without adding routine duplicates.
usm-host --capture-only --native-timestamps --keepalive-ms 50 \
  --stats-interval 1 2>&1 | tee /tmp/usm-capture-keepalive.log

# 7. Full real path. `appsink pull-block` is the only place the application
#    itself waits for the pipeline.
usm-host --peer <chromebook-ip> --stats-interval 1 2>&1 | tee /tmp/usm-host-real.log

# 8. Give VA-API a real frame rate and test the pre-encoder queue.
usm-host --peer <chromebook-ip> --encoder-framerate 60 --stats-interval 1 2>&1 | \
  tee /tmp/usm-host-fps60.log
```

On the **Chromebook**, while moving windows, scrolling and playing video:

```sh
usm-client --sink convert --host <lenovo-ip> --stats-interval 1 2>&1 | \
  tee /tmp/usm-client.log
```

### 9.1 The prediction to check

The portal trace already recorded in §4 gives a quantitative model of the
real cadence. The portal paces itself with

```
delay = clamp(1000/target_fps - copy_time - 1, 6, 1000)
```

and it targets 120 fps, so the 6 ms floor always wins and the cycle collapses
to `copy_time + 6 ms`. The compositor's copy takes one or two 11.2 ms refreshes
(89.5 Hz display), which predicts:

| compositor copy | cycle | rate |
|---|---|---|
| 8.5 ms | 14.5 ms | 69 fps |
| 10.6 ms | 16.6 ms | 60 fps |
| 22.4 ms | 28.4 ms | 35 fps |

That is exactly the 34–69 fps envelope measured on the Lenovo. The
`--native-timestamps` run therefore has a falsifiable expectation:

- `pts` gaps cluster at **14.5 / 16.6 / 28.4 ms**, not at a flat 16.7 ms, and
- `arr` gaps match `pts` gaps, with a drift span of only a few milliseconds.

Measured on the Lenovo, the timer is only a lower bound: a screencopy
completes on the next output commit, so the cadence is further quantised to
one or two 11.17 ms refreshes (**~11.1 / ~22.3 ms**), even with a 60 fps
`max-framerate`. The portal timer explains why the loop does not run faster
than its target; the commit grid explains the actual gap sizes.

If that holds, PipeWire is delivering exactly what the compositor produced,
the application is not the bottleneck, and **no sender-side change can raise
the capture rate**: the copy itself is the limit. The options are then to
stop the portal from pacing (a direct `zwlr_screencopy` backend) or to accept
the source rate and let the receiver present at a steady rate with a bounded
one-frame repeat.

If instead `pts` gaps are a flat 16.7 ms while `arr` gaps are 28 ms and the
drift span grows, the frames already existed and arrived late: the delay is
in PipeWire's delivery to us (buffer queueing, DMA-BUF import, or thread
scheduling), and that is fixable in the sender.

Each capture-only interval prints two lines:

```
capture-only raw 40.9 fps [24.8/17.1/44.8 ms], conv-in ..., queue-drops≈0
capture-only timing n=82 arr 24.4/3.1/61.0 ms, <5ms 12 | pts 16.7/16.7/16.7 ms
  (eq 0, back 0, none 0) | drift -4.0..+1.0 ms span 5.0 | dur 16.7/16.7/16.7 ms
  (none 0, zero 0) | flags 0, off-jumps 0, dmabuf 82/82, memory dmabuf=82,
  multi-mem 0 | new 78/82 (repeat 4, unknown 0), unique-gap 17.2/11.0/44.8 ms
  (58.1 fps), repeat-at 3.1/2.4/3.7 ms
```

Interpretation:

- **The probe has no application pull loop.** It is
  `pipewiresrc ! capsfilter ! queue ! vapostproc ! fakesink sync=false`.
  An irregular `raw` line here cannot be caused by the encoder, the UDP
  sender, or the appsink pull loop. It is either PipeWire/compositor
  production or the GStreamer streaming thread's dequeue.
- **`arr` vs `pts` separates those two.** With `--native-timestamps`,
  `arr` is wall-clock delivery and `pts` is PipeWire's own timestamp:
  - both irregular, drift span small: PipeWire/compositor genuinely produces
    frames irregularly; the app is not delaying them;
  - `pts` steady at ~16.7 ms while `arr` is spiky and the drift span grows:
    the source timestamped regular frames but the GStreamer thread dequeued
    them late or in bursts (scheduling, or buffering inside pipewiresrc/PipeWire);
  - `none` grows instead of `pts`: PipeWire supplied no timestamps at all, so
    only arrival can be measured. Add `GST_DEBUG=pipewiresrc:5,basesrc:5` and
    compare the `spa_buffer` PTS in that log with the negotiated caps.
- **`dur`, `eq`, `none`, `zero`.** A fixed ~16.7 ms duration means the source
  advertised 60 fps; a duration of `0` or `none` means it did not. `eq` counts
  repeated PTS, which is what `resend-last`/keepalive produces; `none` counts
  buffers without a timestamp.
- **`flags`, `off-jumps`, `dmabuf`, `memory`.** Discontinuity flags on every
  buffer, or a jumping `off` sequence, point at buffer reuse/hand-off problems.
  `dmabuf N/N` counts frames whose allocator `mem_type` is `dmabuf`; `memory`
  lists the allocator names actually seen. `memory:DMABuf` is a *caps feature*
  and must not be compared with `mem_type`: the allocator name is the lower-case
  `dmabuf`. `memory fd=…` means the source delivered MemFd/SHM buffers (the
  portal's SHM fallback), so the zero-copy assumption no longer holds.
- **`new`, `repeat`, `unique-gap`, `repeat-at`.** PipeWire puts its
  monotonically increasing `spa_meta_header.seq` in `GST_BUFFER_OFFSET`, so a
  buffer whose `off` equals the previous one is not new screen content: it is
  a keepalive copy (or pipewiresrc's starvation copy of the same pool buffer).
  `new 78/82` means 78 of 82 buffers were new; `unique-gap` is the cadence of
  genuinely new frames only, `repeat-at` is how long each repeat was sent after
  the last new frame. `raw` fps counts deliveries, not unique frames; only
  `unique-gap`/`new` tells you the real content rate. A keepalive copy also
  loses mini-object flags (`flags=0x0`), which corroborates a repeated `off`,
  but flags alone are not proof: some sources deliver fresh buffers with
  `flags=0x0`.
- **`--request-framerate 60` sets `max-framerate`, not `framerate`.** A
  screencast portal publishes `framerate=0/1` (variable) and
  `max-framerate=(fraction)[1/1, N/1]`. A fixed `framerate=60/1` cannot
  intersect `0/1`, so negotiation fails with `not-negotiated`; the portal
  reads `max-framerate` back and paces its copies to it. `max-framerate` is a
  *ceiling*, not a rate: the portal still copies only when the compositor has
  a frame, so an idle desktop produces nothing. On the 89.51 Hz panel a 60 fps
  ceiling yields one copy per refresh whenever possible and two refreshes
  otherwise, so the unique cadence is quantised to ~11.17/22.34 ms rather than
  a flat 16.67 ms.
- **`raw` 60 fps on `--test-source` but low/spiky on the real desktop:**
  PipeWire/compositor delivery is the limiter. The mirror can only be as
  smooth as `raw`; forcing 60 fps with `videorate` only duplicates frames.
  `--keepalive-ms` repeats the *last captured buffer* upstream of the
  conversion with a fresh PTS and the same memory. The repeat is a
  `gst_buffer_copy` of the last buffer, so it keeps the original `off`
  (the sequence number) and drops the flags; `new/repeat` in the timing line
  shows exactly how many were repeats. Keepalive does not invent new pixels,
  but it is not free: a keepalive shorter than the source's normal cadence
  turns every ordinary gap into a duplicate (16 ms on a 22.3 ms gap), so use
  50-100 ms to fill only idle gaps.
- **`raw` fine but `conv-in`/`enc-in` low and the queue at its limit:**
  encoding is behind; input drops are safe but `--queue-buffers` and
  `--encoder-framerate` change the behaviour.
- **Full mode `appsink pull-block`** measures how long the application waits
  for an encoded frame. It does not gate capture unless `queue-drops` starts
  growing; the capture thread is decoupled by the leaky pre-encoder queue.
- `sent` and `pulled` track `enc-out`, but `outbox drops` grows: the network
  or sender thread is behind.
- Receiver `lost`/`disc` grows around motion: the Wi-Fi link is dropping
  bursts; expect an IDR request and a brief recovery.
- Receiver `submitted` high but `rendered` low: the compositor/sink is
  dropping; try `--sink direct`, `--sink gl` or reduce resolution.
- `appsrc N bufs` grows: the decoder or display is behind, not the network.

### 9.2 What the Lenovo runs established

These are measured facts from the ThinkPad (Hyprland, eDP-1 at **89.51 Hz**,
xdg-desktop-portal-hyprland, GStreamer 1.28.9, pipewiresrc from PipeWire
1.6.12), not hypotheses:

1. **The probe was asking the wrong question about DMA-BUF.** `memory:DMABuf`
   is a caps *feature*; the DMA-BUF allocator's `mem_type` is the lower-case
   `dmabuf` (and `gst_is_dmabuf_memory` checks the allocator type, not the
   string). The old check `Memory::is_type("DMABuf")` could never be true, so
   `dmabuf 0/N` on a perfectly normal DMABuf stream was a probe bug. The
   probe now prints the allocator names (`memory dmabuf=N`); a delivered
   MemFd/SHM buffer shows as `memory fd=N`.
2. **`--request-framerate 60` could not negotiate.** The portal publishes
   `framerate=0/1` as a fixed value and the real limit as
   `max-framerate=(fraction)[1/1, N/1]` (xdph `fixate_format`/`build_format`).
   A capsfilter demanding `framerate=60/1` intersects to an empty set, the
   source posts `not-negotiated`, and `set_state(Playing)` fails. The probe
   now asks for `max-framerate=60/1`, which intersects, is read back by the
   portal as `pwVideoInfo.max_framerate`, and sets `sharingData.framerate`.
   The unit test reproduces both halves of the intersection.
3. **The irregularity is in production, not dequeue.** Test 1 showed
   `arr_dt ≈ pts_dt` with a drift span of 0.6 ms (large gaps 103/189/479 ms
   appeared in both clocks), `raw 38.0–61 fps`, and `queue-drops ≈ 0`. Frames
   are timestamped when they are delivered, so the app is not sitting on
   queued frames. The cadence is the portal's pacing
   (`copy_time + ≥6 ms`, quantised to 11.17 ms refreshes) plus periods where
   the compositor produced no new frame at all.
4. **`--request-framerate 60` is honoured, but it is only a ceiling.** The
   fixed build negotiates `framerate=0/1, max-framerate=60/1`; the caps line
   proves negotiation, and xdph reads the negotiated value back into
   `sharingData.framerate` (its source sets it from `max_framerate`). The
   absence of `not-negotiated` confirms the fix. Production still misses the
   11.17 ms commit grid: the measured unique gaps are ~11.1 and ~22.3 ms, mean
   ~17.7 ms (56.6 unique fps), not a flat 16.67 ms. 60 does not divide
   89.51 Hz, so a 60 fps target on this panel is fundamentally a mixture of
   1-refresh and 2-refresh updates. The reported 53-63 fps envelopes match
   that mixture; the 3-4 fps intervals are idle/no-damage time.
5. **Keepalive is a repeat, not new content, and it is identifiable.**
   `keepalive-time` copies `last_buffer` with `gst_buffer_copy`, then advances
   PTS/DTS by the clock elapsed since the last real dequeue. The copy keeps
   `GST_BUFFER_OFFSET` (the producer's `spa_meta_header.seq`) and the same
   memory, but loses mini-object flags (`flags=0x0`). In the 120-buffer
   keepalive run: 77 new offsets, 43 repeats, every repeat `flags=0x0`, every
   repeat still `mem-types=[dmabuf]`; received rate 88.6 buffers/s but unique
   rate 56.6 fps. With `keepalive-time=16 ms` and normal 22.3 ms production
   gaps, a duplicate is inserted in almost every ordinary gap: the real frame
   then follows 2.7-4.5 ms after the keepalive, leaving another ~18.6 ms
   before the next new frame. That is worse than no keepalive for smoothness;
   16 ms is a diagnostic value, not a production setting.
6. **`duration` is the requested/negotiated rate, not the delivered rate.**
   The `--request-framerate 60` run prints `dur=16.667ms` on every buffer
   including irregular ones; the keepalive run (no cap, portal default 120)
   prints `dur=8.333ms` on every buffer while delivering ~56.6 unique fps.
   Only `arr_dt`, `pts_dt`, `unique-gap` and `new/repeat` describe the real
   cadence; `dur` must not be used as evidence of a steady stream.
7. **What is left is idle compositor time, not copy scheduling.** On an idle
   desktop screencopy waits for the next rendered frame, so a multi-hundred-
   millisecond gap is expected and is not a stall. The distinguishing
   experiment is to force continuous damage (play a video or scroll a window)
   and rerun: if the long gaps disappear and unique-gap clusters on the
   11.17 ms grid, the gap was idle compositor time, not PipeWire or the app.
8. **The smallest route to a steady 60 fps is to remove the refresh beat, not
   to add rate conversion.** eDP-1 advertises 1366x768@60.00 Hz (the active
   mode is the custom 89.51 Hz mode). At 60.00 Hz the commit grid is 16.67 ms,
   which matches a 60 fps portal period, so the portal can catch one commit per
   cycle with no duplicates and no extra CPU. `videorate`/keepalive would
   instead duplicate or drop frames to hide the 89.51/60 mismatch. The
   experiment: switch the panel to 60 Hz, rerun capture-only with
   `--trace-buffers`, and check that `unique-gap` collapses to a tight
   ~16.7 ms with `repeat 0`.

None of these numbers, by themselves, prove end-to-end smoothness. The
acceptance test remains the optical one (phone filming both screens), because
a frame can be received, decoded and “submitted” without the compositor ever
presenting it.
