# USM — Architecture

**Project:** USM (Ultra Screen Mirror)
**Sender:** Lenovo IdeaPad 320S-15AST — Artix Linux, Hyprland, x86_64
**Receiver:** ASUS Chromebook CM1406 “Tarkin” — Arch Linux ARM, Hyprland, aarch64
**Transport:** local Wi-Fi, UDP

---

## 1. Shape of the system

```
┌──────────────────────── Lenovo (sender) ─────────────────────────┐
│                                                                    │
│  Hyprland ──► XDG portal ScreenCast ──► PipeWire node (DMA-BUF)   │
│                                             │                      │
│                                   pipewiresrc (no copy)           │
│                                             │                      │
│                                     vapostproc (GPU RGB→NV12)     │
│                                             │                      │
│                                      vah264enc (GPU H.264)        │
│                                             │                      │
│                                      h264parse (SPS/PPS repeat)   │
│                                             │                      │
│                                          appsink                   │
│                                             │                      │
│                                 Rust: packetiser + UDP            │
└─────────────────────────────────────────────┼──────────────────────┘
                                              │  UDP 47800
                                              │  1200-byte datagrams
┌─────────────────────────────────────────────┼──────────────────────┐
│  ASUS Chromebook (receiver)                 ▼                      │
│                                                                    │
│                      Rust: reassembler (newest complete frame)    │
│                                             │                      │
│                                         appsrc                    │
│                                             │                      │
│                                      h264parse                    │
│                                             │                      │
│                              v4l2slh264dec (MT8189 hardware)       │
│                                             │                      │
│                    MM21 DMA-BUF ──► sink (chosen by Phase 2)      │
│                                                                    │
│                              Hyprland, fullscreen 1920×1200        │
└────────────────────────────────────────────────────────────────────┘
```

Rust owns everything that needs policy: the portal handshake, framing,
sequencing, drop decisions, keyframe requests, statistics and the CLI.
GStreamer owns the parts that need deep multimedia knowledge: DMA-BUF
negotiation, VA-API encoding, V4L2 stateless decoding, colour conversion and
Wayland presentation. Re-implementing stateless V4L2 or VA-API buffer
negotiation in Rust would be a large amount of code with no performance
benefit.

---

## 2. Repository layout

```
Cargo.toml                 workspace
crates/usm-protocol/       wire format, packetiser, reassembler
  src/lib.rs               header codec, Packetizer, Reassembler
  tests/udp.rs             lossy loopback integration test
apps/usm-host/             sender
  src/main.rs              CLI, pipeline, UDP, statistics
  src/portal.rs            XDG portal ScreenCast request
apps/usm-client/           receiver
  src/main.rs              CLI, reassembly, decode pipeline, display
docs/
  hardware-audit.md        confirmed capabilities and limitations
  architecture.md          this document
  performance.md           measurements and how to reproduce them
  phase1-feasibility.md    historical: the abandoned USB-C study
tools/
  usm-recv-probe.sh        Phase 2 receiver probe (run on the Chromebook)
  usm-display-probe.sh     Phase 3 display-path measurement (Chromebook)
  usm-loopback-test.sh     receiver self-test on one machine
  usm-e2e-test.sh          Lenovo -> Wi-Fi -> Chromebook end-to-end test
  test-probe-generation.sh regression test for the probe's stream generation
  usm-sink.py              tiny UDP sink used to verify the sender
```

Deliberately small: one library crate with the protocol, two binaries. No
codec, no buffer pool framework, no async runtime beyond the single tokio
runtime used for the portal call.

---

## 3. Wire protocol

One UDP datagram = one fragment of one frame, or one control message.

```
 0      1      2      3      4         8         12     14     16
 +------+------+------+------+------+--------+--------+------+
 | magic| ver  | kind | rsrv | session | frame# | frag | frags|
 +------+------+------+------+------+--------+--------+------+
 | frag offset (u32) | payload len (u16) | flags | rsrv |
 +-------------------+-------------------+-------+------+
 | total frame size (u32)                           |
 +-------------------------------------------------+
 | sender capture timestamp (u64, microseconds)    |
 +-------------------------------------------------+
```

| Field | Width | Meaning |
|---|---|---|
| magic | u16 | `0x5553` |
| version | u8 | `1` |
| kind | u8 | 0 video, 1 hello, 2 hello-ack, 3 keyframe-request, 4 bye |
| reserved | u8 | zero |
| session | u32 | random per sender run |
| frame_id | u32 | monotonically increasing, wrapping |
| frag_index / frag_count | u16/u16 | fragment position |
| frag_offset | u32 | byte offset inside the frame |
| payload_len | u16 | bytes of payload in this datagram |
| flags | u8 | bit 0 keyframe, bit 1 last fragment |
| frame_size | u32 | total encoded frame size |
| timestamp_us | u64 | sender wall clock (Unix epoch, µs) when the frame was queued |

Total header: **36 bytes**. Payload: **1200 bytes** (below the 1436-byte
UDP/IPv4 limit with margin). Overhead: 3.0%.

### Ports

Two UDP ports are used, so a sender and a receiver can each bind the
control port on their own machine:

| Port | Direction | Purpose |
|---|---|---|
| 47800 | both bind | discovery and control (`HELLO`, `HELLO-ACK`, keyframe request, `BYE`) |
| 47801 | receiver binds | the encoded video stream |

The sender sends video to `<receiver ip>:47801`; the control messages travel
over the sender's and the receiver's port 47800. The receiver learns the
sender's address from the source of the `HELLO-ACK`, which is also where it
sends keyframe requests.


### Policies

- **Newest frame wins.** The reassembler keeps exactly one frame in progress.
  A fragment belonging to an older frame is counted as late and dropped. A
  fragment belonging to a newer frame abandons the incomplete older one.
- **Incomplete frames never reach the decoder.** A frame is only handed to
  `appsrc` when every fragment has arrived, so the decoder never sees a
  truncated access unit and never shows tearing artefacts.
- **Bounded memory.** One frame buffer plus one spare, reused. The socket
  receive buffer is 8 MiB; the frame size is capped at 8 MiB.
- **Loss recovery.** The receiver detects a frame-id gap and sends a
  keyframe request; the sender answers with a GStreamer force-key-unit event
  on the encoder, so recovery takes one frame, not one GOP. The request rate
  is bounded by `--keyframe-interval-ms` (default 250 ms).
- **Late data is useless.** Once a newer frame has been accepted, older
  fragments are discarded immediately.

### Why not RTP

RTP/H.264 (`rtph264pay` / `rtph264depay`) is the standard alternative and was
evaluated seriously. It was rejected for v1 because:

1. A jitter buffer adds latency by design. `rtpjitterbuffer latency=0
   drop-on-latency=true` approximates the wanted behaviour but is fiddly to
   tune and still cannot express “drop the whole frame”.
2. RTP cannot discard an incomplete frame before the decoder. A missing
   fragment becomes a truncated access unit and the decoder renders artefacts
   until the next IDR.
3. The sender capture timestamp is needed for latency accounting and fits
   naturally in a custom header.

The custom implementation is ~350 lines with 11 passing tests, including a
lossy loopback test with 2% loss, duplication and reordering. If it develops
bugs, RTP remains a drop-in fallback behind the same interface.

---

## 4. Sender

### 4.1 Capture

The XDG desktop portal (`org.freedesktop.portal.ScreenCast`) is asked for a
monitor with the cursor embedded. The portal returns a PipeWire remote file
descriptor and a node id; `ashpd` handles the D-Bus session.

`pipewiresrc fd=<fd> path=<node>` connects to that remote and receives frames
as **DMA-BUF**. Measured on this machine:

```
capture is video/x-raw(memory:DMABuf), drm-format=(string)AR24,
format=(string)DMA_DRM, width=1366, height=768
```

No CPU copy happens between the compositor and the encoder.

If DMA-BUF negotiation fails the host automatically rebuilds the pipeline with
`memory:SystemMemory` and says so. `--no-dmabuf` forces that path.

### 4.2 Conversion and encoding

`vapostproc` converts AR24 → NV12 in the GPU, `vah264enc` encodes in the GPU.
Settings:

| Setting | Value | Why |
|---|---|---|
| bitrate | 8000 kbit/s | 8 Mbit/s at 768p60 is visually lossless for desktop text |
| rate control | CBR | predictable bandwidth, no bursts on the Wi-Fi |
| key-int-max | 60 | one second of recovery at 60 fps |
| target-usage | 7 | lowest latency encoding mode |
| B-frames | none | no reordering delay |
| `h264parse config-interval` | -1 | repeat SPS/PPS before every IDR |

The encoder output is `video/x-h264, stream-format=byte-stream,
alignment=au`, profile High, level 4.2, 1366×768.

### 4.3 Transport

The encoded frame is copied out of the appsink once (a few tens of kB) and
split into 1200-byte datagrams. The packetiser reuses one scratch buffer, so
there is no per-packet allocation.

The socket send buffer is 4 MiB so that a 100 kB IDR burst does not overflow.

### 4.4 Discovery

The receiver broadcasts `HELLO` once per second on port 47800 until video
arrives; the sender answers with `HELLO-ACK` and starts sending video to
`<receiver ip>:47801`. `--peer <ip>` bypasses discovery entirely.

The sender keeps the last known peer address, so a restarted receiver only
has to send one more `HELLO`.

---

## 5. Receiver

### 5.1 Decode

`appsrc` (live, leaky, 8 MiB) → `h264parse` → `v4l2slh264dec`, which drives
the MT8189 `mtk-vcodec-dec` stateless decoder in `/dev/video5`. The decoder
expects parsed H.264 slices (`S264`) and produces DMA-BUF frames.

**Measured on the Chromebook:** hardware decode works and no software decoder
appears in the pipeline. The decoder's output format is `NV12_16L32S`,
MediaTek's tiled MM21 layout: luma is stored in 16×32 tiles and chroma in
16×16 tiles, tile-major. It is **not** plain NV12 with a padded stride.

The driver allocates capture buffers from the coded picture size rounded up
to 64 pixels (`VCODEC_DEC_ALIGNED_64`), so a 1366×768 stream is stored as
1408×768: luma occupies 1 081 344 bytes and the whole frame 1 622 016 bytes.
GStreamer's `GstVideoInfo` knows the tiling rules and reproduces those strides
and offsets from 64-aligned caps.

**Stale `GstVideoMeta` workaround.** The capture format is negotiated before
the MT8189 driver knows the picture size, so `VIDIOC_G_FMT` returns the 64×64
placeholder and GStreamer copies that into every decoded buffer's
`GstVideoMeta`. The caps still carry 1366×768 from the H.264 SPS, so mapping
the buffer fails with `gst_video_frame_map_id: assertion 'info->width <=
meta->width' failed`. `videoconvert` then forwards the unconverted buffer and
the window stays black at full frame rate. `usm-client` rebuilds the metadata
on the decoder's src pad from the 64-aligned caps layout (visible size
1366×768, driver strides/offsets), before `videoconvert` or the sink can map
it. The repair is logged once, and `--stats-interval 2` reports decoded,
converted and displayed frames plus a luma sample, so a black picture is
distinguishable from a delivery problem.

### 5.2 Display — decided by the Phase 2 probe

`waylandsink` accepts DMA-BUF memory **only** in the `DMA_DRM` form, where a
DRM format and a plane modifier travel with the buffer. The decoder emits
`NV12_16L32S`, which is neither `DMA_DRM` nor one of the plain formats the
sink accepts, so the zero-copy hand-off is rejected with *Unsupported pixel
format*.

The candidate paths, in order of preference:

1. **`videoconvert ! waylandsink` — chosen.** Works on the Chromebook. The
   conversion repacks the tiled frame into linear NV12 (1.5–1.6 MB per frame)
   and is cheap: measured at **1.2 % of one core** on the Lenovo for the full
   1366×768@60 repack. `tools/usm-display-probe.sh` measures the same thing
   on the Chromebook.
2. **DMA-BUF passthrough — not available as it stands.** It would need a
   small element that re-labels the caps to `DMA_DRM` and attaches the
   right DRM format/modifier, *and* a compositor that advertises NV12 in
   `zwp_linux_dmabuf_v1`, *and* a stride the compositor agrees with. All
   three are unverified, so this is a later optimisation, not the shipping
   path.
3. **A GL shader — blocked.** The Chromebook's GL stack resolves to Zink,
   which needs a Vulkan driver that is not installed
   (`VK_ERROR_INCOMPATIBLE_DRIVER`). Native OpenGL ES would come from
   Panfrost, which does not appear to be installed either. Vulkan is *not*
   required for a GL path — Panfrost provides GLES directly — so the next
   step is to check for `panfrost_dri.so` and `MESA_LOADER_DRIVER_OVERRIDE`,
   not to install Vulkan.
4. **A V4L2 M2M converter — unavailable.** No MDP/M2M device is listed on
   this kernel, and `v4l2convert` is not installed.

`--sink auto` (the default) tries the direct path and falls back to the
convert path if the pipeline reports an error. `--sink direct|convert|gl`
forces a path. On the Chromebook, use **`--sink convert`** explicitly: the
direct path is known to fail, so trying it first only delays the first
frame and prints an error.

Two more modes exist for testing without a display:

- `--sink fake` — hardware decode into `fakesink`. Measures the decoder
  alone.
- `--sink software` — software decode into `fakesink`. Validates the whole
  receive path (protocol, reassembly, parsing, decoding) on a machine
  without the MT8189.

`tools/usm-display-probe.sh` measures the cost of each path on the
Chromebook, `tools/usm-loopback-test.sh` proves the receive chain works
end to end on one machine, and `tools/usm-e2e-test.sh` runs the real
Lenovo → Wi-Fi → Chromebook test and reports the CPU the receive chain
uses.

The probe's test stream is generated deterministically: every attempt writes
to its own unique temporary file and the result is published with an atomic
`mv`, so a failed attempt can never leave a half-written file that blocks the
next one. FFmpeg runs with `-nostdin -y`, so it can never stop on an
overwrite prompt. `tools/test-probe-generation.sh` reproduces the original
failure mode with stubs and checks that the generation is repeatable.

### 5.3 Presentation

`waylandsink` runs with `sync=false` and `fullscreen=true`: the newest frame
is presented as soon as it is decoded, without waiting for a media clock.

---

## 6. Statistics

Both binaries print a line every two seconds to stderr.

Sender: encoded fps, captured fps, raw capture fps, bitrate, frames sent,
bytes sent, IDR count, and the delay the frames waited inside the capture +
encode pipeline.

Receiver: pushed fps, decoded fps, converted fps (on the convert path),
displayed fps, bitrate, dropped frames, late packets, duplicate packets,
malformed packets, metadata repairs/failures, luma samples of the decoder and
converter output, and the in-band transport latency (minimum, average,
maximum).

The three capture counters exist because the portal turned out to be the
limiting stage on the sender: `raw` counts buffers leaving `pipewiresrc`,
`captured` counts buffers entering the colour converter, `encoded` counts
frames leaving the encoder. Equal values mean nothing is being dropped
inside the pipeline.

---

## 7. Failure handling

| Failure | Behaviour |
|---|---|
| Portal denied | `usm-host` exits with the portal error message |
| Missing GStreamer plugin | explicit error naming the package to install |
| No client | sender waits for a `HELLO` for 120 s, then exits |
| Client restarts | sender keeps the last known peer; the client re-sends `HELLO` |
| Packet loss | incomplete frame dropped, keyframe requested |
| Decoder error | pipeline bus error is reported with the GStreamer debug string |
| No video for 3 s | client resumes `HELLO` broadcasts |

### Verified so far

| Test | Result |
|---|---|
| Protocol unit tests | 9/9 pass |
| Lossy UDP loopback (2 % loss, duplication, reordering) | pass |
| Sender → UDP → reassembler, 60 fps at 8 Mbit/s | 60 fps pushed, 0 frames lost |
| Lossy relay (2 % loss) | frames dropped as intended, keyframe requested, extra IDRs produced by the sender |
| Sender → UDP → reassembler → `h264parse` → `openh264dec` | 60 fps pushed, **60 fps decoded** |
| Portal capture | DMA-BUF, AR24, 1366×768 |
| MT8189 hardware decode and MM21 display | **not yet tested — needs the Chromebook** |

---

## 8. Build and deployment

### Sender (Artix Linux, x86_64)

```sh
sudo pacman -S gst-plugin-pipewire gst-plugin-va libva-utils
cargo build --release
sudo install -Dm755 target/release/usm-host /usr/local/bin/usm-host
```

Runtime access needed: `/dev/dri/renderD128` (group `render`) and the
Wayland session bus. No root at runtime.

### Receiver (Arch Linux ARM, aarch64)

```sh
sudo pacman -S gstreamer gst-plugins-base gst-plugins-good gst-plugins-bad \
               v4l-utils
cargo build --release
sudo install -Dm755 target/release/usm-client /usr/local/bin/usm-client
```

Runtime access needed: `/dev/video5` (group `video`) and `/dev/dri/renderD128`
(group `render`).

```sh
sudo usermod -aG video,render $USER   # log out and back in afterwards
```

### Running

```sh
# sender
usm-host --peer 192.168.1.77 --bitrate 8000

# receiver (auto-discovery works too)
usm-client --host 192.168.1.48:47800
```

The receiver listens for video on port 47801 and uses port 47800 for
discovery and control. Both are configurable with `--listen` and
`--control-port`.

---

## 9. Testing

```sh
cargo test                        # protocol unit tests + lossy UDP loopback
tools/usm-recv-probe.sh           # on the Chromebook: Phase 2 gate
tools/usm-sink.py 47801 10        # on the sender: watch the datagrams arrive
tools/usm-lossy-proxy.py          # insert loss/reordering in front of a client
usm-host --test-source            # encode a test pattern, no portal dialog
usm-host --capture-only           # measure the capture rate alone
usm-client --sink software        # decode without a display (software decoder)
```
