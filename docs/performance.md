# USM — Performance

All numbers below were measured on the actual hardware unless marked
*projected*. The sender figures come from the Lenovo; the receiver figures
are still to be filled in by the Phase 2 probe on the Chromebook.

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
| Capture rate | 60 fps | **32 fps** (portal + compositor limit) | ❌ see §4 |
| Video bitrate | 8 Mbit/s | 7.94–8.07 Mbit/s | ✅ |
| Receiver decode | hardware | `v4l2slh264dec` / MT8189, no software fallback | ✅ confirmed |
| Receiver display | zero copy if possible | `videoconvert ! waylandsink`; direct DMA-BUF refused by `waylandsink` | ✅ see §7 |
| Receive path (software decoder) | lossless | 60.1 fps pushed → 60.1 fps decoded | ✅ |
| Packet loss handling | drop + resync | incomplete frames dropped, extra IDRs requested and produced | ✅ |
| Glass-to-glass | < 50 ms | not yet measurable (needs both machines) | ⏳ Phase 5 |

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

Three counters are printed by `usm-host`:

| Counter | Meaning |
|---|---|
| raw | buffers leaving `pipewiresrc` |
| captured | buffers entering `vapostproc` |
| encoded | frames leaving the encoder |

They are always equal, so **nothing is dropped inside the pipeline**. The
limit is upstream of GStreamer.

---

## 4. The 32 fps capture ceiling

The portal was re-run with verbose logging (`xdg-desktop-portal-hyprland
-v`) to find the cause. From its own trace:

```
[TRACE] [screencopy] set fps 120, frame took 10.61ms, ms till next refresh -2.28
[TRACE] [screencopy] set fps 120, frame took 22.38ms, ms till next refresh -14.05
```

Measured inter-frame interval of the produced frames: **average 31.05 ms,
minimum 9.7 ms, maximum 47.4 ms → 32.2 fps**.

The portal paces itself with

```
delay = clamp(1000/framerate - frame_took - 1, 6, 1000)
```

so the cycle is `copy_time + at least 6 ms`. The compositor's screencopy
takes 10–24 ms (one or two 89.5 Hz refreshes), which puts the floor at
17–30 ms per frame, i.e. 33–58 fps, with an observed average of 32 fps.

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
| Socket buffers | 4 MiB send (host), 8 MiB receive (client) |

Not yet measured — fill in after the receiver exists.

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

# capture rate alone
usm-host --capture-only

# datagram flow
python3 tools/usm-sink.py 47801 10

# loss and reordering in front of a receiver
python3 tools/usm-lossy-proxy.py --listen 127.0.0.1:47802 \
    --target 127.0.0.1:47803 --loss 0.02 --reorder 0.01

# portal internals (verbose trace)
kill $(pgrep -f xdg-desktop-portal-hyprland)
setsid /usr/lib/xdg-desktop-portal-hyprland -v > /tmp/portal.log 2>&1 &
```
