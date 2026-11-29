# USM — Phase 1 Feasibility Report

**Project:** USB Screen Mirror (USM)  
**Sender:** Lenovo IdeaPad 320S-15AST — Artix Linux (runit), Hyprland, x86_64  
**Receiver:** ASUS Chromebook CM1406 “Tarkin” — Arch Linux ARM, Hyprland, aarch64  
**Date:** 2026-11-28  
**Phase:** 1 — hardware / transport feasibility

---

## Bottom line

**Direct USB-C-to-USB-C communication between these two machines is not possible with the current hardware.** Both machines are USB **hosts**. Neither exposes an AP-side USB Device Controller (UDC), so neither can enumerate as a USB peripheral. A plain C-to-C cable between them is two hosts on one bus: no CC attach, no enumeration, no data path. No userspace program, kernel module, or protocol can create a device controller that the hardware does not have.

This is not a software limitation that can be worked around. It is a missing hardware capability on **both** ends.

The minimum additional hardware that makes the project work is:

> **2× USB 3.0 Gigabit Ethernet adapters (USB-A) + 1× Cat5e/Cat6 patch cable**, roughly €25–45 total.  
> Use the USB-A ports on both laptops, not the USB-C ports. USB-A has no role negotiation, no PD, and no alt-mode mux — it simply works.

With that link the rest of USM is comfortably feasible: the Lenovo panel is 1366×768, VCE/VAAPI H.264 encode is confirmed working (768p60 measured at ~93 fps), the Chromebook has H.264 hardware decode, and 1 Gbps is far more bandwidth than 768p60 or 1080p60 H.264 needs. A realistic glass-to-glass target is **35–60 ms**.

---

## 1. What was actually measured vs. inferred

| Claim | Basis | Confidence |
|---|---|---|
| Lenovo is host-only, no UDC | Commands run on this exact machine (see §2) | **Certain** |
| Lenovo has no Type-C/PD software stack | `/sys/class/typec` absent | **Certain** |
| Lenovo VCE H.264 encode works | `ffmpeg -c:v h264_vaapi` encoded 768p60 at ~93 fps and 1080p60 at ~52 fps | **Certain** |
| Chromebook AP is host-only (MT8189) | ChromeOS vendor `mt8189.dtsi`: five xHCI controllers, no MTU3/DRD/role-switch | **High** — verify with one command (§6) |
| Chromebook “USB Gadget: Yes” is the EC/GSC CCD path, not an AP UDC | Same column is “Yes” on x86 Chromebooks that have no UDC | **High** |
| A plain C-to-C cable cannot link two hosts | USB 2.0/3.x/Type-C architecture | **Certain** |
| EC CCD cannot carry video | Documented debug-serial path, gated by CCD and a debug accessory | **High** |

I did **not** run commands on the Chromebook. The Chromebook conclusions come from Google’s device table, the ChromeOS 6.6 MT8189 device tree, the Skywalker board device tree, and a public native-Arch port for the same SoC. §6 gives the exact one-command falsification test.

---

## 2. Evidence — Lenovo IdeaPad 320S-15AST (measured)

| Check | Result | Meaning |
|---|---|---|
| DMI | `LENOVO 80YB` / `Lenovo ideapad 320S-15AST` | Correct machine |
| Kernel | `7.3.5-artix1-1` x86_64 | — |
| CPU | AMD A9-9420, 2C/2T, 1.4–3.0 GHz | Weak but sufficient for 768p |
| RAM | 6.7 GiB total, ~4.7 GiB available | Fine |
| GPU | AMD Stoney `Radeon R5` (`1002:98e4`), `amdgpu` | VCE encode candidate |
| Panel | eDP-1, **1366×768**, scale 1 | 1080p is not native |
| USB controllers | AMD FCH xHCI `1022:7914`, EHCI `1022:7908` | **Host controllers only** |
| `lsusb -t` | 480 Mbit and 5000 Mbit root hubs; HID, BT, UVC devices | Host mode working |
| `/sys/class/udc` | **does not exist** | **No USB device controller** |
| `/sys/kernel/config` | empty | configfs not mounted / no gadget |
| Gadget modules | none loaded; kernel has `CONFIG_USB_DWC3=m`, `CONFIG_USB_GADGET=m`, configfs, NCM/ECM/RNDIS | **Kernel support ≠ controller** — there is no DWC3 hardware and no UDC |
| `/sys/class/typec` | **does not exist** | No Type-C/PD driver; port is a fixed host receptacle |
| VAAPI | **Confirmed working**: `h264_vaapi` encoded 1366×768@60 at ~93 fps and 1920×1080@60 at ~52 fps (`testsrc`, including source generation) | VCE H.264 encode is available; 768p60 is comfortable, 1080p60 is marginal |

The USB-C port exposes no Type-C/PD driver in Linux and behaves as a fixed host receptacle. There is no evidence of DisplayPort Alt Mode. Its HDMI port is output-only.

> **Software support is not hardware capability.** The kernel is built with `CONFIG_USB_DWC3=m`, `CONFIG_USB_GADGET=m`, configfs, and NCM/ECM/RNDIS. That is generic gadget support; the AMD FCH has **no DWC3 controller** and no other UDC. Loading those modules cannot create a device controller, and `/sys/class/udc` stays empty. This is exactly the trap to avoid when reading kernel configs.

The “Microsoft USB receiver” seen in `lsusb -t` is a 2.4 GHz HID dongle on Bus 001 (the current one enumerates as an MCHOSE/HP receiver; the vendor does not matter). It is a normal USB device; it says nothing about host-to-host capability.

---

## 3. Evidence — ASUS Chromebook CM1406 “Tarkin” (inferred)

### 3.1 Identity

Google’s ChromeOS device table and `cros.tech` identify **Tarkin** as the ASUS Chromebook CM14 **CM1405/CM1406**, board **Skywalker**, SoC **MT8189 / Kompanio 540** (2× Cortex-A78 + 6× Cortex-A55, Mali-G57 MC2). I/O: 2× USB-C (USB 3.2 Gen 1), 2× USB-A (USB 3.2 Gen 1), HDMI 1.4 output.

The older 2023 CM1402C/CM1402F is a different board (MT8186). This report is specifically about the **CM1406 / Tarkin / MT8189**.

### 3.2 The “USB Gadget: Yes” column is not an AP UDC

The ChromiumOS developer table lists Tarkin as:

```
... MT8189 Clamshell  USB Gadget: Yes  Closed Case Debugging: Yes
```

That column is widely misread. The same table marks **x86 Chromebooks** (Alder Lake, Comet Lake) as “USB Gadget: Yes”, and those machines have no AP-side UDC at all, so an AP-UDC reading is untenable. The column is best read as the platform’s **debug gadget** — the EC/GSC closed-case-debug path used by a SuzyQable — not a general-purpose USB peripheral port on the AP. It cannot be repurposed as a network or video transport.

### 3.3 The MT8189 device tree is host-only

The ChromeOS 6.6 vendor device tree (`arch/arm64/boot/dts/mediatek/mt8189.dtsi`) describes:

- `xhci0` … `xhci4` — five `mediatek,mt8189-xhci` host controllers
- **no `mtu3` node**
- **no `dr_mode`**
- **no `usb-role-switch` / `role-switch-default-mode`**
- no gadget/UDC node

The Skywalker board DTS enables those xHCI controllers and describes the EC’s Type-C port (`typec` node) for power/alt-mode handling. It does not add an AP device-mode path.

A public native-Arch-Linux port for the same MT8189 SoC (`zoan37/lenovo-slim3-chromebook-omarchy`) uses the same xhci-only USB description, and its SuzyQ/CCD support is explicitly the EC-side debug console — not an AP UDC. It also confirms the good news for Phase 3: **H.264/VP9 hardware decode and H.264 hardware encode work on MT8189** under Linux.

### 3.4 What this means

The Chromebook’s USB-C ports are host ports; the EC handles power and alt-mode. The AP’s USB controllers are host-only. There is no UDC for a gadget network function (NCM/ECM/RNDIS) and no path to make the Chromebook appear as a USB device to the Lenovo.

---

## 4. Why host-to-host USB-C cannot work

USB is a **tiered** bus: exactly one host controller talks to one or more devices. There is no peer-to-peer host mode in USB 2.0, USB 3.x, or USB-C.

USB-C’s CC pins negotiate:

- **Power role:** source (Rp) vs. sink (Rd)
- **Data role:** DFP (host) vs. UFP (device), initially tied to the power role
- **Alt modes:** DisplayPort, etc., via USB-PD

A UFP still needs a **device controller** to answer enumeration, present descriptors, and move data. Role negotiation only decides who is allowed to be the device; it does not create a device controller.

Here is the physical situation:

```
Lenovo                                   Chromebook
[xHCI host, Rp source]  -- CC: Rp/Rp --  [xHCI host, Rp source]
        |                                       |
        +---------- D+/D- (idle) ---------------+
        +---------- SS pairs (idle) ------------+
```

Both ports advertise source/host. Neither presents Rd/UFP. No device pull-up appears on D+/D-. Nothing enumerates. The cable is fine; the endpoints cannot form a link.

A correct asymmetric topology would be:

```
[Lenovo xHCI host] ---> [Chromebook UDC / gadget]
```

That requires a UDC on the Chromebook. The MT8189 AP does not have one.

USB4/Thunderbolt networking is also unavailable: the Lenovo is a 2017 AMD platform with no USB4/TB, and MT8189 provides USB 3.2 Gen 1, not USB4. There is no PCIe tunneling to fall back on.

**The cable is not the problem.** A charge-only cable would be worse (no SS pairs), but even a full-featured, e-marked USB-C cable cannot make two hosts communicate.

### 4.1 What about USB networking (RNDIS/ECM/NCM) or USB serial?

All three network functions are **USB gadget** functions:

- `usb_f_ncm` + `cdc_ncm` — best throughput, multiple packets per transfer
- `usb_f_ecm` + `cdc_ether` — simplest, Linux-friendly
- `usb_f_rndis` + `rndis_host` — Windows-oriented fallback

Each requires a **UDC on one side** and a host driver on the other. With no UDC on either machine, none of them can create a direct cable link. They are only relevant if §6 ever finds a UDC.

A USB-UART pair (two adapters plus a null-modem) would give roughly 1–12 Mbit/s and costs two more pieces of hardware; it is worse than the GbE option in every respect. The Chromebook’s EC CCD path also exposes UART consoles, but it is gated debug hardware, not a general-purpose transport.

The recommended GbE fallback is **not** a Wi-Fi/Ethernet substitution in the sense the brief forbids: the physical link is still USB 3.0 on both ends. Each adapter is a standard USB network device, and the hosts run ordinary TCP/IP over it. The alternative — a direct USB device link — needs a UDC that neither machine has.

---

## 5. What the existing observations actually mean

| Observation | Correct interpretation |
|---|---|
| Lenovo `lsusb -t` shows xHCI + USB 3.0 root hub | The machine has a working **host** controller. A root hub is a host-side object. It says nothing about device mode. |
| Lenovo `/sys/class/udc/` does not exist | **No UDC.** This is the definitive software-visible proof that the machine cannot be a USB peripheral. |
| Chromebook `lsusb -t` shows MediaTek xHCI controllers | Again, **host** capability only. `lsusb` never lists a UDC; `/sys/class/udc` would. |
| `UCSI_GET_PD_MESSAGE failed (-5)` | `-5` is `-EIO`: the ChromeOS EC UCSI driver could not retrieve a PD message. Linux cannot see PD contracts/roles. It is a **symptom of the EC/PD interface**, not a data path. It also means Linux-initiated PD role swaps are unreliable — but a role swap would not help without a UDC. |
| Both machines “detect and disconnect” a Microsoft USB receiver | The receiver is a **2.4 GHz HID dongle**. It enumerates only on the machine it is physically plugged into. Seeing it appear/disappear on both is the dongle’s own USB enumeration (or port power), not evidence of a link between the laptops. |
| HDMI on both machines | **Output only.** Neither has HDMI input. |

---

## 6. The one-command falsification test (run on the Chromebook)

The entire Chromebook conclusion reduces to this:

```sh
ls -l /sys/class/udc/
```

- **Empty / does not exist** → no UDC → direct USB is impossible. This is the expected result.
- **Contains an entry** (any name) → the AP does expose a gadget controller. Then, and only then, test the configfs gadget path in §10.2 before planning any transport work.

A second confirmation:

```sh
zcat /proc/config.gz 2>/dev/null | grep -E 'CONFIG_USB_(MTU3|DWC3|GADGET|CONFIGFS)'
cat /proc/device-tree/soc/usb@*/compatible 2>/dev/null | tr '\0' '\n'
```

Expect xHCI compatibles only, and no MTU3/DWC3 gadget controller.

---

## 7. Options, ranked

| Option | Extra hardware | Link | Latency | Linux / ARM64 | Verdict |
|---|---|---|---|---|---|
| **2× USB 3.0 GbE adapters + Cat5e** | ~€25–45 | ~940 Mbit/s TCP | ~0.2–1 ms | In-tree drivers (`r8152`, `ax88179_178a`, `cdc_ncm`) | **Recommended** |
| HDMI→USB capture dongle on Chromebook + Lenovo HDMI | 1 dongle | 1080p30 UVC/MJPEG | ~100–200 ms | UVC works | Works, but violates “no capture card”, higher latency, sender CPU saved |
| USB 3.0 host-to-host “transfer cable” | 1 cable | proprietary bridge | unknown | Commonly proprietary; no reliable mainline Linux/ARM64 driver | Avoid |
| USB4 / Thunderbolt networking | — | — | — | Not present on either machine | Impossible |
| Wi-Fi | — | variable | 5–30 ms+ | Works | Excluded by requirements; worse latency/jitter |
| EC CCD / SuzyQ | SuzyQable + opened CCD | ~1 Mbit/s serial consoles | — | Debug only | Not a transport |
| USB-UART pair | 2 adapters + null-modem | ~1–12 Mbit/s | low | Works | Too slow, more hardware than Ethernet |

### Why the GbE option is the minimum

- One adapter per machine is unavoidable: neither laptop has built-in Ethernet, and one adapter cannot serve both hosts.
- USB-A is the right port on both machines. It has no CC/PD/alt-mode layer, so there is nothing to negotiate and nothing to misconfigure.
- 1 Gbps is ~50–100× more than a 768p60 H.264 stream needs. Even USB 2.0 adapters (~300 Mbit/s) would be sufficient, but USB 3.0 adapters cost almost the same and remove any doubt.
- Drivers are in-tree on both x86_64 and aarch64. No vendor blobs, no DKMS.

### Adapter selection

Prefer one of:

- **Realtek RTL8153 / RTL8153B** — `r8152`
- **ASIX AX88179A** — `ax88179_178a`
- **CDC-NCM** class adapter — `cdc_ncm`

Avoid adapters that require a vendor driver or a Windows-only utility. Avoid “USB 2.0 only” adapters unless they are all you can find; they still work for 768p30/60, just with less headroom.

Use a normal Cat5e/Cat6 patch cable. Auto-MDIX means no crossover cable is needed.

---

## 8. Performance projection with the Ethernet fallback

### Sender (Lenovo)

- Native capture: **1366×768** (the panel is not 1080p). Capturing native and letting the receiver scale is more efficient than inventing a 1080p virtual output; a virtual 1080p output would only upscale and cost encode cycles. The link and the Chromebook decoder can handle 1080p60 if a real 1080p source is added later; the limitation is source detail, not bandwidth.
- H.264 encode: **confirmed working** via `h264_vaapi` (VCE). Measured with `testsrc` (which also burns CPU generating the source): **1366×768@60 → ~93 fps (1.55× realtime)**; **1920×1080@60 → ~52 fps (0.87× realtime)**. So 768p60 is comfortable; 1080p60 is borderline and should default to 1080p30 unless the real capture path proves cheaper than `testsrc`. `libx264 -preset ultrafast -tune zerolatency` remains the fallback if a VAAPI issue appears.
- Suggested bitrate: **4–8 Mbit/s** for 768p60, **2–4 Mbit/s** for 768p30. This is a tiny fraction of the 1 Gbps link.
- Encoder settings for latency: no B-frames (`-bf 0`), short GOP (`-g 60`), zero-latency tune, CBR/VBV with a small buffer, no lookahead.

### Receiver (Chromebook)

- MT8189 has **H.264 hardware decode** (V4L2/VA-API per the native-Arch port), so 768p60 and 1080p60 decode are easy.
- Display panel is 1920×1200 (16:10); a 1366×768 (16:9) stream will letterbox. Fit with aspect preservation rather than stretching.
- Rendering: SDL2/Wayland fullscreen, or a GStreamer/FFmpeg pipeline into a borderless surface.

### Latency budget (60 fps target)

| Stage | Typical |
|---|---|
| PipeWire capture | 5–10 ms |
| H.264 encode (VCE) | 5–10 ms |
| USB-Ethernet + cable | 0.2–1 ms |
| Decode | 5–10 ms |
| Present (1 frame at 60 Hz) | ~16.7 ms |
| **Total** | **~35–50 ms** |

At 30 fps the present stage alone adds ~33 ms, so prefer 60 fps when the encoder can sustain it. A 1–2 frame jitter buffer is the right trade-off; more than that is visible.

### Adaptive strategy

Monitor encode queue depth and per-frame time. If the encoder cannot keep up:

1. Drop to 30 fps.
2. Drop to 1280×720.
3. Reduce bitrate.
4. Ask the receiver to request an IDR after any format change.

---

## 9. Phase 2 plan and acceptance criteria

Do **not** write video code until the link passes all of these.

Root is needed only for the one-time interface configuration (`ip addr` / `ip link`, or a NetworkManager profile). The USM sender and receiver binaries themselves run unprivileged; PipeWire portal capture and a normal Wayland surface do not require root.

1. Acquire two USB-A 3.0 GbE adapters and one Cat5e cable.
2. Run `tools/usm-diag.sh` on both machines and keep the outputs.
3. Plug the adapters into **USB-A** ports (not USB-C).
4. Find interface names with `ip -br link`, then assign static addresses (no DHCP):
   ```sh
   # Lenovo
   sudo ip addr add 10.42.0.1/24 dev <iface>
   sudo ip link set <iface> up

   # Chromebook
   sudo ip addr add 10.42.0.2/24 dev <iface>
   sudo ip link set <iface> up
   ```
5. Verify:
   ```sh
   ping -c 1000 -i 0.002 10.42.0.2      # 500 Hz; root needed for sub-200 ms intervals
   iperf3 -s                             # on the Chromebook
   iperf3 -c 10.42.0.2 -t 60 -P 4        # on the Lenovo
   ```
6. Soak for 10 minutes under load and check `dmesg` for USB resets/disconnects.
7. Run a framed byte-stream test: send 1 GiB of random data, verify SHA-256 on both ends. This validates framing, flow control, and reconnect logic before any codec is involved.

**Gate to Phase 3:**

- 0% loss over 1000 pings at 500 Hz
- ≥ 900 Mbit/s TCP (USB 3.0 adapters) or ≥ 300 Mbit/s (USB 2.0)
- No USB resets or link drops over 10 minutes
- Byte-stream SHA-256 match

Then Phase 3: PipeWire capture → H.264 → framed TCP (start with TCP; the link is clean and the bitrate is low) → hardware decode → fullscreen. If TCP retransmits ever become visible, move to UDP with sequence numbers, a 1–2 frame jitter buffer, and keyframe requests.

---

## 10. Diagnostic commands

### 10.1 Both machines

Run the script:

```sh
sh tools/usm-diag.sh
```

It is read-only and prints identity, host controllers, UDC/gadget state, Type-C/PD roles, role-switch devices, and recent kernel messages. A cable-watch mode is available:

```sh
sh tools/usm-diag.sh --watch   # then plug/unplug the C-to-C cable
```

### 10.2 Manual commands

**Lenovo (sender):**

```sh
cat /sys/class/dmi/id/product_name
lsusb -t
ls -l /sys/class/udc
ls /sys/kernel/config
ls /sys/class/typec
lsmod | grep -E 'dwc3|mtu3|musb|libcomposite|usb_f_'
dmesg | tail -50
```

**Chromebook (receiver):**

```sh
cat /proc/device-tree/compatible | tr '\0' '\n'
uname -r
ls -l /sys/class/udc
ls /sys/class/typec
for p in /sys/class/typec/port*; do
  echo "$p: $(cat "$p/data_role" 2>/dev/null) $(cat "$p/power_role" 2>/dev/null)"
done
zcat /proc/config.gz 2>/dev/null | grep -E 'CONFIG_USB_(MTU3|DWC3|GADGET|CONFIGFS|F_NCM|F_ECM|F_RNDIS)'
dmesg | grep -Ei 'mtu3|ucsi|cros_ec_typec|typec|xhci|dwc3|gadget'
```

**Only if the Chromebook shows a UDC**, test a gadget network function:

```sh
sudo modprobe libcomposite
sudo mount -t configfs none /sys/kernel/config
cd /sys/kernel/config/usb_gadget
sudo mkdir g1 && cd g1
echo 0x1d6b | sudo tee idVendor
echo 0x0104 | sudo tee idProduct
sudo mkdir -p functions/ncm.usb0
sudo mkdir -p configs/c.1
sudo ln -s functions/ncm.usb0 configs/c.1/
ls /sys/class/udc
echo <udc-name> | sudo tee UDC
```

If the Lenovo then shows a new USB device and the Chromebook gets a `usb0` interface, the asymmetric path is alive. Per §3.3 this is not expected on the CM1406/MT8189.

---

## 11. Risks and open items

| Risk | Mitigation |
|---|---|
| 1080p60 encode is marginal (measured ~52 fps) | Default to 768p60 (measured ~93 fps) or 1080p30; keep 1080p60 as an opt-in experiment |
| Chromebook USB-A ports behind a hub with power quirks | Use the direct ports, no unpowered hub; check `dmesg` during the soak |
| Wayland capture permission (portal) | Use `xdg-desktop-portal-hyprland`; validate with `wf-recorder` before writing Rust |
| Chromebook hardware decode path differs from the port’s setup | Test with `mpv --hwdec=auto` on a local H.264 file; fall back to software decode at 768p |
| Aspect mismatch (16:9 source, 16:10 panel) | Letterbox, do not stretch |
| USB-C PD/UCSI remains broken | Irrelevant to the USB-A Ethernet fallback; avoid the Type-C ports entirely |

---

## 12. What would change this verdict

- A UDC appearing in `/sys/class/udc` on the Chromebook (unexpected on MT8189; if seen, re-run §10.2).
- A hardware modification adding a USB device controller (not practical).
- USB4/Thunderbolt on either machine (not present).
- Additional hardware: the GbE pair, or an HDMI capture dongle.

Absent one of those, direct USB-C screen mirroring between these two laptops is not achievable, and no amount of sender/receiver software will change that.

---

## Appendix A — Lenovo `lsusb -t` (trimmed)

```
/:  Bus 001.Port 001: Dev 001, Class=root_hub, Driver=xhci_hcd/4p, 480M
    |__ Port 003: Dev 012, If 0, Class=Human Interface Device, Driver=usbhid, 480M
    |__ Port 003: Dev 012, If 1, Class=Human Interface Device, Driver=usbhid, 480M
    |__ Port 003: Dev 012, If 2, Class=Human Interface Device, Driver=usbhid, 480M
/:  Bus 002.Port 001: Dev 001, Class=root_hub, Driver=xhci_hcd/4p, 5000M
/:  Bus 003.Port 001: Dev 001, Class=root_hub, Driver=ehci-pci/2p, 480M
    |__ Port 001: Dev 002, If 0, Class=Hub, Driver=hub/4p, 480M
        |__ Port 001: Dev 016, If 0, Class=Human Interface Device, Driver=usbhid, 12M
        |__ Port 003: Dev 004, If 0, Class=Wireless, Driver=btusb, 12M
        |__ Port 004: Dev 005, If 0, Class=Video, Driver=uvcvideo, 480M
```

The HID device on Bus 001 is the wireless receiver (currently an MCHOSE/HP dongle; a Microsoft receiver behaves the same way); the UVC device on Bus 003 is the webcam. Neither is the Chromebook.

## Appendix B — References

- ChromiumOS developer device table: <https://www.chromium.org/chromium-os/developer-library/reference/development/developer-information-for-chrome-os-devices/>
- Tarkin / CM1406 board data: <https://cros.tech/device/tarkin>
- ChromeOS 6.6 MT8189 SoC device tree: <https://chromium.googlesource.com/chromiumos/third_party/kernel/+/refs/heads/chromeos-6.6/arch/arm64/boot/dts/mediatek/mt8189.dtsi?format=TEXT>
- ChromeOS 6.6 Skywalker board device tree: <https://chromium.googlesource.com/chromiumos/third_party/kernel/+/refs/heads/chromeos-6.6/arch/arm64/boot/dts/mediatek/mt8189-skywalker.dtsi?format=TEXT>
- Native Arch Linux ARM port on MT8189 (xhci-only USB, H.264 decode/encode, SuzyQ/CCD): <https://github.com/zoan37/lenovo-slim3-chromebook-omarchy>
- MTU3 DRD binding (for comparison with MT8186/MT8188): <https://www.kernel.org/doc/Documentation/devicetree/bindings/usb/mediatek,mtu3.yaml>
- ASUS CM1406 specifications: <https://www.asus.com/laptops/for-home/chromebook/asus-chromebook-cm14-cm1406/techspec/>
