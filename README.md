# USM — Ultra Screen Mirror

Low-latency screen mirroring from a Lenovo IdeaPad 320S-15AST (Artix Linux,
Hyprland, x86_64) to an ASUS Chromebook CM1406 “Tarkin” (Arch Linux ARM,
Hyprland, aarch64) over local Wi-Fi.

Two independent Rust executables:

- **`usm-host`** — portal capture → VA-API H.264 encode → UDP.
- **`usm-client`** — UDP reassembly → MT8189 hardware H.264 decode → Wayland.

```
Hyprland ─► portal ─► PipeWire (DMA-BUF) ─► vapostproc ─► vah264enc ─► UDP
                                                                       │
Wayland ◄─ waylandsink ◄─ v4l2slh264dec ◄─ h264parse ◄─ appsrc ◄──────┘
```

---

## Status

| Phase | State |
|---|---|
| 1 — hardware audit | ✅ done — [docs/hardware-audit.md](docs/hardware-audit.md) |
| 2 — receiver decode test | ✅ **passed** on the Chromebook — hardware decode confirmed |
| 3 — sender capture + encode | ✅ implemented and measured on the Lenovo |
| 4 — network transport | ✅ implemented, protocol unit-tested over lossy UDP |
| 5 — full mirroring | 🔄 in progress — end-to-end test script ready, needs both machines |
| 6 — optimisation | planned: capture rate, detile shader, latency measurement |
| 7 — usability | planned: config file, auto-reconnect, fullscreen toggle |

### What is confirmed

- The Lenovo captures the Hyprland desktop **zero-copy** through the portal:
  `video/x-raw(memory:DMABuf), drm-format=AR24, 1366×768`.
- VCE encodes 768p60 at ~93 fps (FFmpeg) / 65 fps (full GStreamer path) with
  the application itself adding no measurable CPU over the raw pipeline.
- The sender sustains 8 Mbit/s at 60 fps into a UDP stream, with 3% protocol
  overhead and unit-tested loss/reorder/duplicate handling.
- The complete receive path works: 60 fps pushed through the reassembler,
  `h264parse` and a decoder, with zero frames lost over loopback.
- Packet loss is handled as designed: incomplete frames are dropped, the gap
  is detected, a keyframe is requested and the sender answers with an extra
  IDR.
- **The Chromebook decodes H.264 in hardware** through `/dev/video5`
  (`v4l2slh264dec`), with no software decoder in the pipeline. Its output
  format is `NV12_16L32S`, MediaTek's tiled MM21 layout (16×32 luma tiles,
  16×16 chroma tiles, tile-major), *not* a linear format.
- **The decoder hands out a stale `GstVideoMeta`.** The capture format is
  negotiated before the driver knows the picture size, so the metadata says
  64×64 while the caps and the picture are 1366×768. The receiver repairs the
  metadata on the decoder's src pad before `videoconvert` maps the buffer;
  without the repair the window stays black at 60 fps.
- **The display path is `v4l2slh264dec ! videoconvert ! waylandsink`.** The
  zero-copy hand-off is refused because `waylandsink` only accepts DMA-BUF as
  `DMA_DRM`; the conversion repacks the tiled frame, measured at 1.2 % of one
  core on the Lenovo.


### Known limitation

The portal + compositor capture stack on this laptop tops out at **~32 fps**,
not 60. The portal's trace shows the compositor's screencopy taking 10–24 ms
per frame plus the portal's 6 ms floor. Details and options:
[docs/performance.md §4](docs/performance.md).

---

## Install

### Sender (Artix Linux)

```sh
sudo pacman -S gst-plugin-pipewire gst-plugin-va libva-utils
cargo build --release
sudo install -Dm755 target/release/usm-host /usr/local/bin/usm-host
```

### Receiver (Arch Linux ARM)

```sh
sudo pacman -S gstreamer gst-plugins-base gst-plugins-good gst-plugins-bad \
               v4l-utils
cargo build --release
sudo install -Dm755 target/release/usm-client /usr/local/bin/usm-client
sudo usermod -aG video,render $USER     # log out and back in
```

Neither binary needs root at runtime. The receiver needs read/write access
to `/dev/video5` (group `video`) and `/dev/dri/renderD128` (group `render`).

---

## Run

```sh
# on the Chromebook
usm-client --host 192.168.1.48

# on the Lenovo (the portal will ask which screen to share — approve it)
usm-host --peer 192.168.1.77 --bitrate 8000
```

Without `--peer`, the sender waits for the client's `HELLO` broadcast and
picks the peer up automatically. `usm-client` prints its statistics every two
seconds; `usm-host` does the same.

Two UDP ports are used: **47800** for discovery and control (`HELLO`,
`HELLO-ACK`, keyframe requests) and **47801** for the video stream.

Useful flags:

| Flag | Binary | Meaning |
|---|---|---|
| `--peer <ip>` | host | receiver address (default: auto-discovery) |
| `--host <ip[:port]>` | client | sender control address (default: broadcast discovery) |
| `--control-port <port>` | both | discovery/control port (default 47800) |
| `--video-port <port>` | host | port the receiver listens on (default 47801) |
| `--listen <ip:port>` | client | video port to listen on (default 0.0.0.0:47801) |
| `--bitrate <kbit/s>` | host | encoder bitrate (default 8000) |
| `--gop <frames>` | host | keyframe interval (default 60) |
| `--width/--height` | host | force a capture size (scaled on the GPU) |
| `--sink auto\|direct\|convert\|gl\|software\|fake` | client | display path (default `auto`; use `convert` on the Chromebook) |
| `--fullscreen <bool>` | client | fullscreen window (default true) |
| `--decoder-device` | client | e.g. `/dev/video5` |
| `--keyframe-interval-ms <ms>` | client | minimum gap between keyframe requests (default 250) |
| `--test-source` | host | encode a test pattern instead of the desktop |
| `--source-file <file>` | host | send a pre-encoded H.264 file (no portal, no encoder) |
| `--capture-only` | host | measure the capture rate alone |
| `--dry-run` | client | reassemble and measure, no decoder |

---

## Next step (phase 5 — the real end-to-end test)

Copy the tree to both machines. On the Chromebook:

```sh
./tools/usm-display-probe.sh       # measure the display paths and the CPU cost
./tools/usm-loopback-test.sh       # prove the receive chain works on one machine
./tools/usm-e2e-test.sh receiver <lenovo-ip> convert
```

On the Lenovo, once the receiver is running:

```sh
./tools/usm-e2e-test.sh sender <chromebook-ip> --test-source
```

Use `--test-source` first (no portal dialog to approve). Drop it to mirror
the real desktop — then a human has to approve the XDG portal dialog.

### What a good run looks like

With the test pattern, the Chromebook must show the SMPTE colour bars and the
receiver must print, once per run:

```text
usm-client: repaired decoder metadata: was 64x64, now 1366x768 ...
usm-client: 60.0 fps pushed, 60.0 decoded, 60.0 converted, 60.0 displayed, ...
           ..., decoded luma .../255 (min ..., max ...), converted luma ...
```

`decoded`, `converted` and `displayed` climbing together is the important
part: it proves that frames are not only decoded but also converted and handed
to the sink. The `luma` sample proves the picture is not black. Run the
receiver by hand for the full diagnostics:

```sh
# On the Chromebook:
./target/release/usm-client --sink convert --host <lenovo-ip> --stats-interval 2

# On the Lenovo:
./target/release/usm-host --test-source --peer <chromebook-ip>
```

If the window stays black, capture where the pixels stop:

```sh
GST_DEBUG=v4l2*:5,videometa:5 ./target/release/usm-client --sink convert 2>&1 | \
  tee /tmp/usm-debug.log | grep -E "decoder output|layout:|metadata:|repaired|assertion"

# Does the sink work at all, without the decoder?
gst-launch-1.0 videotestsrc pattern=smpte ! \
  video/x-raw,width=1366,height=768,framerate=60/1 ! videoconvert ! waylandsink

# Can GStreamer repack the tiled format on this machine?
gst-launch-1.0 videotestsrc pattern=smpte num-buffers=120 ! \
  video/x-raw,format=NV12_16L32S,width=1366,height=768,framerate=60/1 ! \
  videoconvert ! waylandsink
```

`tools/usm-display-probe.sh` answers the remaining display questions with
measurements rather than guesses: how much CPU `videoconvert` costs, where
the pixels travel, whether the compositor accepts NV12 DMA-BUF, whether
Panfrost (native GLES on Mali, no Vulkan needed) is installed, and what the
DRM plane modifiers are. Its results decide whether the software conversion
is good enough or a zero-copy path is worth building.

Two other things need a human on this side:

- **Approve the portal dialog** when `usm-host` starts: the XDG portal asks
  which screen to share, and the request times out after 180 s.
- **Switch both machines to the 5 GHz SSID** `Livebox-A4A0_EX`. The Lenovo is
  currently on the 2.4 GHz network at 130 Mbit/s; the 5 GHz one offers
  1170 Mbit/s. The password is not stored in a place this session can read.

---

## Documentation

| File | Contents |
|---|---|
| [docs/hardware-audit.md](docs/hardware-audit.md) | confirmed capabilities, limitations, recommended pipeline |
| [docs/architecture.md](docs/architecture.md) | design, wire protocol, build and deployment |
| [docs/performance.md](docs/performance.md) | measurements, the 32 fps analysis, latency method |
| [docs/phase1-feasibility.md](docs/phase1-feasibility.md) | historical: the abandoned USB-C study |

## Development

```sh
cargo test                    # protocol unit tests + lossy UDP loopback test
cargo build --release

./tools/test-probe-generation.sh   # regression test for the probe's stream generation
./tools/usm-loopback-test.sh       # receive chain over the loopback interface
python3 tools/usm-sink.py 47801 10      # watch the sender's datagrams arrive
python3 tools/usm-lossy-proxy.py        # insert loss/reordering in front of a client
usm-host --test-source                  # no portal dialog needed
usm-host --capture-only                 # capture rate only
usm-host --source-file stream.h264      # send a pre-encoded file, no encoder needed
usm-client --sink software              # decode without a display
cargo run --release --example meta_probe -- --meta 64x64 --caps 1366x768 \
                                        --layout 1408x768
                                        # reproduce the stale-metadata bug
```
