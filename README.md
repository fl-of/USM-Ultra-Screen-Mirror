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
| 5 — full mirroring | 🔄 in progress — both binaries instrumented; real Lenovo capture measurement pending |
| 6 — optimisation | 🔄 in progress — sender drop/threading fixed; capture-rate work remains |
| 7 — usability | planned: config file, auto-reconnect, fullscreen toggle |

### What is confirmed

- The Lenovo captures the Hyprland desktop **zero-copy** through the portal:
  `video/x-raw(memory:DMABuf), drm-format=AR24, 1366×768`.
- VCE encodes 768p60 at ~93 fps (FFmpeg) / 65 fps (full GStreamer path) with
  the application itself adding no measurable CPU over the raw pipeline.
- The sender sustains 8 Mbit/s at 60 fps into a UDP stream **with the
  synthetic test source**, with 3% protocol overhead and unit-tested
  loss/reorder/duplicate handling. Real desktop capture is variable-rate; see
  the known limitation below.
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

The portal + compositor capture stack on this laptop averages **~32 fps**,
not 60, and it is **variable-rate**: an idle desktop can produce very few
frames while motion produces bursts. Synthetic `--test-source` is smooth
because it is a constant 60 fps generator; it does not exercise PipeWire,
the portal or the compositor. Details and the diagnostic procedure:
[docs/performance.md §3.1 and §9](docs/performance.md).

The latest sender also removes three failure modes that made the real stream
worse than the capture rate alone would suggest: encoded frames are no longer
silently dropped by the appsink, UDP sending runs on its own thread, and a
dropped encoded frame now forces an IDR instead of corrupting the picture
until the next GOP.

> **Not yet validated on the Lenovo.** The instrumentation and the sender
> changes compile and pass the protocol/receiver tests on the Chromebook, but
> the real portal/VA-API path must be measured on the Lenovo. Use the commands
> in [docs/performance.md §9](docs/performance.md) and compare
> `--capture-only` with and without `--test-source`.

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
picks the peer up automatically. Both programs print a diagnostic block every
`--stats-interval` seconds (default 2). The sender's block covers capture,
conversion/encode, pipeline latency and transport; the receiver's covers
transport, decode, submitted vs rendered frames, queue depth and keyframe
recovery. See [docs/architecture.md §6](docs/architecture.md) for the fields.

Two UDP ports are used: **47800** for discovery and control (`HELLO`,
`HELLO-ACK`, keyframe requests, `BYE`) and **47801** for the video stream.
Closing the receiver's display window, pressing Ctrl+C, or sending `SIGTERM`
stops the receiver cleanly; the sender keeps waiting for the next `HELLO`.

## Launchers (double-click)

Two small Bash launchers remove the terminal typing:

| Script | Machine | What it does |
|---|---|---|
| `usm-host.sh` | **Lenovo** (sender) | asks for the Chromebook IP, switches eDP-1 to 60 Hz if needed, runs `usm-host`, then restores the display |
| `usm-client.sh` | **ASUS Chromebook** (receiver) | asks for the Lenovo IP and runs `usm-client --sink convert` |

Build the release binaries first (each machine needs its own checkout and
binary; the repository paths do not have to match):

```sh
cargo build --release
```

Then make the launchers executable once per checkout:

```sh
chmod +x usm-host.sh usm-client.sh
```

Launch them by double-clicking in the file manager. If your file manager asks,
choose **Run in Terminal** / **Execute**. When the script is already running
in a terminal it runs directly; when it is launched by a double-click it finds
an installed terminal (kitty, foot, alacritty, xfce4-terminal, konsole,
gnome-terminal or xterm) and opens the script there. No terminal is spawned
twice.

Both devices must be on the **same local network**. Enter the other machine's
IPv4 address when prompted (for example `192.168.1.48` on the Lenovo,
`192.168.1.77` on the Chromebook). The Lenovo will ask the XDG portal which
screen to share — approve it.

The sender launcher changes the monitor **at runtime only**
(`hyprctl keyword monitor`); it never edits `~/.config/hypr`. It saves the
original mode, position and scale, and restores them when `usm-host` exits,
including on Ctrl+C or a termination signal. The receiver launcher never
changes the Chromebook's refresh rate.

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
| `--encoder-framerate <fps>` | host | advertise a fixed rate to the encoder / pace file replay (default 0 = source, files 60) |
| `--queue-buffers <n>` | host | bounded pre-encoder queue; oldest input frames are dropped first (default 2) |
| `--keepalive-ms <ms>` | host | repeat the last buffer with a fresh PTS after N ms of idle (default 0 = off; repeats keep the old offset) |
| `--no-dmabuf` | host | use shared memory instead of DMA-BUF |
| `--stats-interval <s>` | both | seconds between diagnostic blocks (default 2) |
| `--sink auto\|direct\|convert\|gl\|software\|fake` | client | display path (default `auto`; use `convert` on the Chromebook) |
| `--fullscreen` | client | request a fullscreen window (default true) |
| `--decoder-device` | client | e.g. `/dev/video5` |
| `--keyframe-interval-ms <ms>` | client | minimum gap between keyframe requests (default 250) |
| `--test-source` | host | encode a test pattern instead of the desktop |
| `--source-file <file>` | host | send a pre-encoded H.264 file (no portal, no encoder) |
| `--capture-only` | host | measure the capture rate alone (works with `--test-source`) |
| `--native-timestamps` | host | capture-only: keep PipeWire's PTS instead of replacing it with arrival time |
| `--trace-buffers <n>` | host | capture-only: print PTS/duration/flags/arrival for the first N raw buffers |
| `--request-framerate <fps>` | host | capture-only: cap the portal's production rate via `max-framerate` (0 = portal default) |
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

If the real desktop stutters while `--test-source` is smooth, run the
sender-side comparison in [docs/performance.md §9](docs/performance.md); it
separates PipeWire capture irregularity from encoder, queue and transport
effects with the new per-stage statistics.

### What a good run looks like

With the test pattern, the Chromebook must show the SMPTE colour bars and the
receiver must print, once per run:

```text
usm-client: repaired decoder metadata: was 64x64, now 1366x768 ...
usm-client: 60.0 fps in 7.90 Mbit/s, 60.0 dec, 60.0 conv, 60.0 submitted, 60.0 rendered, 0.0 sink-dropped, kf 2/1 req, lost 0, late 0, dup 0, bad 0, disc 0, push-fail 0
usm-client: frame gap 16.7/15.9/19.4 ms, push 0.04/0.01/0.09 ms, appsrc 0 bufs 0.0 KiB, transport 0.4 ms (min 0.1, max 6.3), meta repairs 120, failures 0, decoded luma 96.0/255 (min 0, max 235)
```

`dec`, `submitted` and `rendered` climbing together is the important part: it
proves frames are decoded, handed to the sink and actually presented by the
sink. The luma sample proves the picture is not black. On the `convert` path
`conv` must track `dec`; sinks without a `stats` property report
`rendered`/`sink-dropped` as `n/a`.

Run the receiver by hand for the full diagnostics:

```sh
# On the Chromebook:
./target/release/usm-client --sink convert --host <lenovo-ip> --stats-interval 1

# On the Lenovo:
./target/release/usm-host --test-source --peer <chromebook-ip> --stats-interval 1
```

Then compare with real capture. The sender now prints capture intervals,
per-stage rates, queue depth, outbox drops and effective socket buffers; the
receiver prints frame gaps, `appsrc` depth, submitted vs rendered frames and
keyframe requests. The interpretation table and the exact commands are in
[docs/performance.md §9](docs/performance.md). In short:

```sh
# On the Lenovo, without the receiver:
usm-host --capture-only --stats-interval 1
usm-host --capture-only --test-source --stats-interval 1

# Then the real stream:
usm-host --peer <chromebook-ip> --stats-interval 1
usm-host --peer <chromebook-ip> --no-dmabuf --stats-interval 1
usm-host --peer <chromebook-ip> --encoder-framerate 60 --stats-interval 1
```

If `raw` is smooth with `--test-source` but irregular with the desktop, the
limiter is the portal/compositor capture path, not the encoder or the
network.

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
./tools/usm-loopback-test.sh /tmp/stream.h264 fake
                                   # receive chain over the loopback interface
python3 tools/usm-sink.py 47801 10      # watch the sender's datagrams arrive
python3 tools/usm-lossy-proxy.py        # insert loss/reordering in front of a client
usm-host --test-source                  # no portal dialog needed
usm-host --capture-only                 # capture rate only (real desktop)
usm-host --capture-only --test-source   # capture rate only (synthetic reference)
usm-host --source-file stream.h264      # replay a file at 60 fps, no encoder needed
usm-client --sink software              # decode without a display
cargo run --release --example meta_probe -- --meta 64x64 --caps 1366x768 \
                                        --layout 1408x768
                                        # reproduce the stale-metadata bug
```

