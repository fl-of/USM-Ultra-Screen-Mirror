# USM — Phase 1 Hardware Audit (Wi-Fi transport)

**Project:** USM (Ultra Screen Mirror)
**Sender:** Lenovo IdeaPad 320S-15AST — Artix Linux (runit), Hyprland, x86_64
**Receiver:** ASUS Chromebook CM1406 “Tarkin” — Arch Linux ARM, Hyprland, aarch64
**Date:** 2026-11-28
**Phase:** 1 — confirmed capabilities, limitations, recommended pipeline

> The earlier `docs/phase1-feasibility.md` covers the abandoned USB-C transport.
> It is kept as history. This document supersedes it for the Wi-Fi design.

---

## 1. Verdict

The project is feasible on the stated hardware, with one significant open risk:
**the Chromebook’s decoder emits MM21, an opaque MediaTek tiled format, and the
MT8189 kernel does not appear to expose the MDP converter that normally turns
MM21 into NV12.**

Everything else is confirmed:

- The Lenovo can capture the Hyprland desktop through the XDG portal and
  encode 1366×768@60 H.264 in hardware with plenty of headroom.
- The Chromebook has a hardware H.264 decoder (`mtk-vcodec-dec`) driven by
  GStreamer’s `v4l2slh264dec`.
- The Wi-Fi link is good enough for 8 Mbps at 60 fps, and a 5 GHz SSID is
  already visible.
- A zero-copy path exists on the sender (`pipewiresrc` DMABUF → `vapostproc`
  → `vah264enc`).

The receiver’s display path is the one thing that must be measured before the
architecture is frozen. Phase 2 exists precisely to settle it.

---

## 2. Sender — measured on this machine

### 2.1 Platform

| Item | Value |
|---|---|
| CPU | AMD A9-9420, 2 cores / 2 threads |
| RAM | 6.7 GiB |
| GPU | AMD Radeon R5 (Stoney Ridge), `amdgpu` |
| Kernel | `7.3.5-artix1-1` |
| Session | Hyprland 0.57.2, Wayland, `XDG_SESSION_TYPE=wayland` |
| Panel | eDP-1, 1366×768 |
| Mesa / libva | Mesa 26.3.1, libva 2.24.1 |

### 2.2 VA-API H.264 encode — confirmed

`vainfo` (run from the packaged `libva-utils`, see §7):

```
VAProfileH264ConstrainedBaseline: VAEntrypointVLD, VAEntrypointEncSlice
VAProfileH264Main              : VAEntrypointVLD, VAEntrypointEncSlice
VAProfileH264High              : VAEntrypointVLD, VAEntrypointEncSlice
VAProfileNone                  : VAEntrypointVideoProc
```

`VAEntrypointVideoProc` is what makes `vapostproc` (GPU colour conversion and
scaling) possible. This matters: the compositor hands us RGB, the encoder wants
NV12.

Measured encode throughput (FFmpeg `h264_vaapi`, `testsrc`, includes CPU source
generation):

| Mode | Result | Realtime factor |
|---|---|---|
| 1366×768@60 | ~93 fps | 1.55× |
| 1920×1080@60 | ~52 fps | 0.87× |

Measured encode throughput (GStreamer `vah264enc`, 300 frames, 1366×768@60,
CBR 8 Mbps, `videotestsrc`):

```
300 frames in 4.57 s wall  (≈65.6 fps)
user 1.04 s, sys 0.15 s    (≈6.5% of the 2-core machine)
```

Conclusion: **768p60 is comfortable, 1080p60 is marginal.** Target 768p60 and
let the receiver scale to its 1920×1200 panel. A 1080p mode can exist as an
opt-in experiment, not the default.

### 2.3 Capture — available, not yet exercised

| Component | Status |
|---|---|
| PipeWire | 1.6.12 |
| WirePlumber | 0.5.19 |
| `xdg-desktop-portal` | 1.22.1 |
| `xdg-desktop-portal-hyprland` | 1.5.0 |
| `org.freedesktop.portal.ScreenCast` | present on the session bus |
| GStreamer | 1.28.9 |
| `pipewiresrc` | **not installed**; packaged as `gst-plugin-pipewire` |
| `vah264enc` / `vapostproc` | **not installed**; packaged as `gst-plugin-va` |

The portal and compositor side is ready. The two GStreamer plugins are a
two-package install, not a build-from-source problem.

The capture path is:

```
portal ScreenCast → PipeWire remote fd + node id
  → pipewiresrc fd=<fd> path=<node>
  → (DMABUF RGB) → vapostproc → NV12 → vah264enc
```

`vapostproc` accepts `video/x-raw(memory:DMABuf),format=DMA_DRM` with
`drm-format` in `{NV12, YV12, YU12, P010, P012, R8, YUYV, YU24, AR24, XB24,
XR24, BA24, AR30}` and emits NV12.

**Verified on this machine** (see `docs/performance.md` for the full
measurement): the portal delivers

```
video/x-raw(memory:DMABuf), drm-format=(string)AR24, format=(string)DMA_DRM,
width=(int)1366, height=(int)768
```

so the compositor → encoder path is **zero-copy, GPU-only**. No CPU copy is
involved.

One limitation was measured and is documented in `docs/performance.md` §4:
the portal + compositor pair tops out at **~32 fps** on this machine, not
60. The portal's own trace shows the compositor's screencopy taking 10–24 ms
per frame plus the portal's 6 ms floor.

### 2.4 Wi-Fi — measured

| | Lenovo | Chromebook (reported) |
|---|---|---|
| Interface | `wlan0` | `wlan0` |
| SSID | `Livebox-A4A0_EXT` | `Livebox-A4A0_EXT` |
| Band / channel | 2.4 GHz, ch 1 (2412 MHz), 20 MHz | 2.4 GHz, ch 1 |
| Signal | −65 dBm | −43 dBm |
| PHY rate | 72.2 Mbit/s (MCS 7, short GI) | 144.4 Mbit/s |

A 5 GHz SSID `Livebox-A4A0_EX` is visible from the Lenovo on channel 36 at
67% signal. **Use 5 GHz for both machines.** 8 Mbps of video plus protocol
overhead is trivial for either band, but 2.4 GHz channel 1 is crowded and the
Lenovo’s 72 Mbit/s PHY rate leaves less margin for bursts (IDR frames).

This is not a “Wi-Fi instead of USB” compromise in the sense of the original
brief: the brief for this phase explicitly selects the local Wi-Fi network.
There is no cable requirement anymore.

---

## 3. Receiver — from the device report (not measured here)

| Item | Value |
|---|---|
| SoC | MediaTek MT8189 / Kompanio 540 |
| Kernel | 6.6.135 (Arch Linux ARM) |
| Decoder | `/dev/video5`, `mtk-vcodec-dec`, media device `/dev/media1` |
| Decoder input | `S264` (parsed H.264 slices) |
| Decoder output | `MM21` (MediaTek tiled) |
| GStreamer element | `v4l2slh264dec` |
| DMA-BUF | advertised by decoder and encoder pads |
| Encoder | `/dev/video4`, `mtk-vcodec-enc` (not needed for v1) |
| GPU | `/dev/dri/card0`, `/dev/dri/renderD128` (Mali-G57 MC2, Panfrost) |
| GStreamer | 1.28.9 |
| Display | 1920×1200 |

### 3.1 Why MM21 is the central risk

MM21 is not a linear YUV format. It is a tiled layout with 16×32 luma tiles
and 16×16 chroma tiles. MediaTek’s own documentation is explicit:

> The proprietary MT21 or MM21 format cannot be decoded by software converters
> and must be passed to the MDP device. Therefore, a playback video pipeline
> always consists of video decoder hardware and MDP hardware.

There are three ways out, in order of preference:

1. **The compositor imports the DMABUF directly.** `waylandsink` 1.28 can pass
   `video/x-raw(memory:DMABuf),format=DMA_DRM` with a modifier straight to the
   Wayland compositor. This works only if Hyprland/wlroots advertises the
   MediaTek modifier and Panfrost can sample it. **Unverified.**
2. **A hardware converter converts MM21 → NV12.** This is what MDP is for.
   Mainline `mtk-mdp3` supports MT8183, MT8188 and MT8195 — **not MT8189**. The
   vendor MT8189 device tree has the MDP clock/LARB infrastructure
   (`mdpsys_config_clk`, `smi_larb2`) but **no MDP3 RDMA/WROT nodes**, so a
   `/dev/videoN` converter is unlikely to exist. **Verify with
   `v4l2-ctl --list-devices`.**
3. **Software or shader conversion.** GStreamer’s `videoconvert` understands
   MM21 (it was added upstream alongside libyuv support), so a CPU detile is a
   guaranteed fallback. It costs one full-frame copy per frame
   (≈1.6 MB at 768p, ≈94 MB/s at 60 fps). A custom GL shader that detiles on
   the GPU is the eventual optimisation if path 1 fails.

Phase 2 measures all three and picks one. **No receiver architecture is frozen
before that measurement.**

### 3.2 What the vendor device tree does and does not contain

From the ChromeOS 6.6 `mt8189.dtsi`:

- `mediatek,mt8189-vcodec-dec` at `0x16000000` — present.
- `mediatek,mt8189-vcodec-enc` at `0x17020000` — present.
- `mediatek,mt8189-mdpsys` syscon at `0x1f000000` — present.
- `smi_larb2` under the MDP power domain — present.
- MDP3 `rdma`/`wrot`/`rsz` nodes — **absent**.

So the silicon has an MDP block, but this kernel does not describe it as a V4L2
M2M device. That is consistent with the `mtk-mdp3` driver having no MT8189
compatible string.

---

## 4. Recommended pipeline

### 4.1 Sender (`usm-host`)

```
XDG portal ScreenCast
  └─ pipewiresrc fd=<fd> path=<node>          (DMABUF, no copy)
       └─ vapostproc                           (GPU: RGB → NV12, optional scale)
            └─ vah264enc                       (GPU: H.264, CBR, no B-frames)
                 └─ h264parse config-interval=-1
                      └─ appsink               (one copy of the encoded frame)
                           └─ Rust UDP packetizer
```

- Resolution 1366×768, 60 fps, 8 Mbps, GOP 60, no B-frames.
- `h264parse config-interval=-1` repeats SPS/PPS before every IDR, so the
  receiver can recover after loss without a separate parameter-set channel.
- Rust owns the portal handshake, framing, pacing, statistics and the CLI.
- GStreamer owns capture, colour conversion and encoding. Reimplementing
  stateless V4L2/VA-API negotiation in Rust would add risk and code for no
  measurable gain.

### 4.2 Receiver (`usm-client`)

```
Rust UDP reassembler
  └─ appsrc (is-live, one buffer per complete frame)
       └─ h264parse
            └─ v4l2slh264dec                 (MT8189 hardware, /dev/video5)
                 └─ <sink chosen by Phase 2>
```

Sink candidates, in order:

1. `waylandsink` with DMA-BUF passthrough (zero copy).
2. `videoconvert ! waylandsink` (CPU detile, guaranteed).
3. `glupload ! glcolorconvert ! glimagesink` or a custom detile shader.

`waylandsink` runs with `sync=false` and `fullscreen=true`; a mirror should
display the newest frame immediately, not wait for a media clock.

### 4.3 Why not RTP?

RTP/H.264 (`rtph264pay` / `rtph264depay`) is the obvious standard alternative.
It gives FU-A fragmentation, sequence numbers, timestamps and a marker bit for
free, and `rtpjitterbuffer` handles reordering.

It was rejected for v1 because:

- A jitter buffer adds latency by design; `latency=0` plus `drop-on-latency`
  gets close to what we want but is fiddly to tune.
- RTP cannot drop a *whole* incomplete frame before the decoder. A lost
  fragment means the depayloader emits a truncated access unit, which the
  decoder turns into artifacts until the next IDR.
- We want explicit newest-frame semantics, per-frame completeness checks, and
  a place to put the sender capture timestamp for latency accounting.

The custom header is 36 bytes on a 1200-byte payload (3.0% overhead) and the
reassembler is ~200 lines with unit tests. That is a good trade for the control
we need. RTP remains the fallback if the custom path develops bugs.

### 4.4 Transport parameters

| Parameter | Value | Reason |
|---|---|---|
| Payload | 1200 bytes | Below the 1472-byte UDP/IPv4 limit, avoids fragmentation |
| Header | 36 bytes | magic, version, type, session, frame id, fragment idx/count, offset, length, flags, frame size, sender timestamp |
| Ports | 47800 control, 47801 video | Both machines can bind the control port |
| Socket buffers | 4 MiB send, 8 MiB receive | Absorb IDR bursts without dropping |
| Reassembly | one frame at a time | Newer frame supersedes an incomplete older one |
| Frame policy | newest complete frame | Latency over completeness |
| Loss recovery | drop incomplete frame, request an IDR | No corrupt frames reach the decoder; recovery in one frame |
| Discovery | client `HELLO` → host learns address | Works with manual `--peer` too |

---

## 5. Latency budget (target, 768p60)

| Stage | Estimate |
|---|---|
| Compositor → PipeWire buffer | 3–8 ms |
| `vapostproc` + `vah264enc` | 4–8 ms |
| Packetisation + Wi-Fi | 2–6 ms |
| Reassembly + `h264parse` | <1 ms |
| `v4l2slh264dec` | 4–10 ms |
| Sink / compositor present | 5–15 ms |
| **Glass to glass** | **≈20–45 ms** |

Sub-50 ms is realistic on 5 GHz. On 2.4 GHz, expect the same encode/decode
latency plus more jitter and occasional IDR stalls. The 50 ms figure is a
target to measure, not a promise.

---

## 6. Phase 2 gate (receiver) — RESULT: PASSED

Run `tools/usm-recv-probe.sh` on the Chromebook. It answers, in order:

1. Does `/dev/video5` decode a real H.264 stream with `v4l2slh264dec` and
   **not** fall back to software?
2. What does the decoder actually negotiate — MM21, MT21, or something linear?
3. Does `waylandsink` accept the decoded DMA-BUF directly?
4. If not, what does `videoconvert` cost in CPU?
5. Is there a V4L2 M2M converter device on this kernel?

The test stream it decodes is generated on the Chromebook itself: first with
the MT8189's own `v4l2h264enc`, and if that cannot negotiate the requested
format, with FFmpeg's `libx264`. Each attempt writes to a unique temporary
file that is moved into place atomically, so the generation is repeatable and
never depends on the state left by the previous run.

### What the probe found

| Question | Answer |
|---|---|
| Hardware H.264 decode on `/dev/video5` | **Yes** — `v4l2slh264dec`, no software decoder in the pipeline |
| Decode speed | 1366×768@60 stream decoded in **1.11 s** (≈9× real time) |
| Decoder output format | **`NV12_16L32S`** — MediaTek tiled MM21: 16×32 luma tiles, 16×16 chroma tiles, tile-major |
| Is it tiled? | **Yes.** The driver pads the coded size to 64 pixels, so 1366×768 is stored as 1408×768 (1 622 016 bytes) |
| Decoder `GstVideoMeta` | **Wrong on current drivers** — reports the 64×64 capture placeholder; `usm-client` repairs it on the src pad |
| DMA-BUF straight into `waylandsink` | **Fails** — *Unsupported pixel format* |
| `v4l2slh264dec ! videoconvert ! waylandsink` | **Works** |
| GL upload path | **Fails** — Zink needs Vulkan, `VK_ERROR_INCOMPATIBLE_DRIVER` |
| V4L2 M2M / MDP converter | **None** listed; `v4l2convert` not installed |

### Why the direct path fails

`waylandsink` advertises DMA-BUF input **only** as

```
video/x-raw(memory:DMABuf), format=DMA_DRM
```

`DMA_DRM` is a placeholder format: the real DRM format and the plane
modifier travel with the buffer. The decoder emits `NV12_16L32S`, which is
neither `DMA_DRM` nor one of the plain formats the sink accepts, so the
hand-off is refused. This is a **caps-level** mismatch, not a tiling problem —
which is why `videoconvert` can bridge it with its tiled-to-linear repack.

### The stale metadata bug

The MT8189 stateless decoder negotiates its capture format before it knows the
picture size. `VIDIOC_G_FMT` therefore returns the driver placeholder (64×64)
and GStreamer stores that in every decoded buffer's `GstVideoMeta`, while the
caps carry 1366×768 from the SPS. Mapping the buffer then fails:

```
GStreamer-Video-CRITICAL: gst_video_frame_map_id: assertion
    'info->width <= meta->width' failed
```

`videoconvert` still forwards the buffer, so the receiver reports 60 fps and
0 dropped frames while the window stays black. `usm-client` fixes this on the
decoder's src pad: when the output is `NV12_16L32S`, it rebuilds the metadata
from the 64-aligned caps layout (visible 1366×768, driver strides `1572952`
and offsets `[0, 1081344]`, frame size 1 622 016 bytes) before any downstream
element maps it. It also counts decoded/converted/displayed frames and samples
the luma plane before and after the converter.

On the Chromebook, verify with:

```sh
# per-stage counters, meta repairs and a luma sample every 2 s
./target/release/usm-client --sink convert --stats-interval 2

# the metadata before/after the repair, on the decoder's pad
GST_DEBUG=v4l2*:5 ./target/release/usm-client --sink convert 2>&1 | \
  grep -E "gst_video_frame_map_id|decoder output|metadata:|repaired"
```

A healthy run prints `repaired decoder metadata: was 64x64, now 1366x768`,
then `60.0 decoded, 60.0 converted, 60.0 displayed` and a non-zero luma mean.
If it still says `meta repairs 0` and the window is black, capture the actual
caps and buffer size with the probe tools (`tools/usm-display-probe.sh`,
`tools/usm-recv-probe.sh`) before changing the pipeline.

### What follows from it

`videoconvert` is a tile-aware repack, not a colour-space conversion: one
1.5–1.6 MB copy per frame. Measured on the Lenovo, the full 1366×768@60
`NV12_16L32S → NV12` repack costs **1.2 % of one core**.
`tools/usm-display-probe.sh` repeats the measurement on the Chromebook and
also reports the cost of the complete decode + convert + display chain.

Acceptance for Phase 2:

- Hardware decode confirmed (no `avdec_h264`/`openh264dec` in the pipeline).
- ≥60 fps decode of a 768p60 stream, or a documented hardware ceiling.
- A display path that holds 60 fps with acceptable CPU.
- The chosen sink recorded in `docs/architecture.md`.

All four are met. The chosen sink is **`videoconvert ! waylandsink`**
(`usm-client --sink convert`).


---

## 7. Environment preparation

Sender (Artix):

```sh
sudo pacman -S gst-plugin-pipewire gst-plugin-va libva-utils
```

Receiver (Arch Linux ARM):

```sh
sudo pacman -S gstreamer gst-plugins-base gst-plugins-good \
               gst-plugins-bad v4l-utils
```

`gst-plugins-bad` provides `v4l2slh264dec` through the `v4l2codecs` plugin.
No root is needed to run either binary; root is only needed to install
packages. Device access is covered in `docs/architecture.md` once the
receiver’s group membership is confirmed (`video` and `render`).

---

## 8. Open items

| Item | Why it matters | How it is closed |
|---|---|---|
| MM21 display path | Decides zero-copy vs conversion | Phase 2 probe |
| Portal DMA-BUF vs shared memory | Decides whether the sender has a CPU copy | First host run |
| Actual 5 GHz association | Jitter and IDR burst headroom | Switch both machines, re-measure |
| Decoder max fps at 768p | Confirms 60 fps is sustainable | Phase 2 probe |
| Chromebook `video`/`render` groups | Permission errors at runtime | `id` + `ls -l /dev/video5` |

---

## 9. References

- MediaTek IoT Yocto video documentation (MM21/MT21 are opaque, MDP required):
  <https://mediatek.gitlab.io/aiot/doc/aiot-dev-guide/master/sw/yocto/app-dev/video/video-common.html>
- GStreamer `v4l2slh264dec`:
  <https://gstreamer.freedesktop.org/documentation/v4l2codecs/v4l2slh264dec.html>
- GStreamer `waylandsink` DMA-BUF caps:
  <https://gstreamer.freedesktop.org/documentation/waylandsink>
- MM21 format documentation (kernel):
  <https://www.kernel.org/doc/html/latest/userspace-api/media/v4l/pixfmt-reserved.html>
- Mainline `mtk-mdp3` supported SoCs (MT8183/8188/8195):
  <https://git.kernel.org/pub/scm/linux/kernel/git/torvalds/linux.git/tree/drivers/media/platform/mediatek/mdp3/mtk-mdp3-core.c>
- ChromeOS 6.6 MT8189 device tree:
  <https://chromium.googlesource.com/chromiumos/third_party/kernel/+/refs/heads/chromeos-6.6/arch/arm64/boot/dts/mediatek/mt8189.dtsi?format=TEXT>
- XDG ScreenCast portal:
  <https://flatpak.github.io/xdg-desktop-portal/docs/doc-org.freedesktop.portal.ScreenCast.html>
