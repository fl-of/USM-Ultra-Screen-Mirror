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
| 2 — receiver decode test | ⏳ **waiting for the Chromebook** — [tools/usm-recv-probe.sh](tools/usm-recv-probe.sh) |
| 3 — sender capture + encode | ✅ implemented and measured on the Lenovo |
| 4 — network transport | ✅ implemented, protocol unit-tested over lossy UDP |
| 5 — full mirroring | ⏳ blocked on phase 2 (the MM21 display path is undecided) |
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
- The Chromebook's decoder is present but its output format (MM21) has no
  confirmed display path yet. That is exactly what phase 2 measures.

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
| `--sink auto\|direct\|convert\|gl\|software\|fake` | client | display path (default `auto`) |
| `--fullscreen <bool>` | client | fullscreen window (default true) |
| `--decoder-device` | client | e.g. `/dev/video5` |
| `--keyframe-interval-ms <ms>` | client | minimum gap between keyframe requests (default 250) |
| `--test-source` | host | encode a test pattern instead of the desktop |
| `--capture-only` | host | measure the capture rate alone |
| `--dry-run` | client | reassemble and measure, no decoder |

---

## Next step (phase 2)

Copy the tree to the Chromebook, then run:

```sh
./tools/usm-install-client.sh     # packages, permissions, build, install
./tools/usm-recv-probe.sh         # the phase 2 gate
```

The probe answers the questions that decide the receiver architecture:

1. Does `/dev/video5` decode H.264 in hardware with `v4l2slh264dec`?
2. Does `waylandsink` accept the decoded DMA-BUF directly?
3. If not, what does the software (`videoconvert`) path cost?
4. Is there a V4L2 M2M converter (MDP) on this kernel?

Send the output back (`$TMPDIR/usm-probe/summary.txt` and the log files)
and the receiver is finished.

The probe exits non-zero if any check failed, so it can be used as a gate in
a script. Useful options:

| Option | Effect |
|---|---|
| `--no-display` | skip the display paths, decode only |
| `--gen-only` | only produce the test stream, then stop |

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
python3 tools/usm-sink.py 47801 10      # watch the sender's datagrams arrive
python3 tools/usm-lossy-proxy.py        # insert loss/reordering in front of a client
usm-host --test-source                  # no portal dialog needed
usm-host --capture-only                 # capture rate only
usm-client --sink software              # decode without a display
```
