#!/bin/sh
# usm-diag.sh — USM Phase 1 USB capability probe
#
# Read-only. Run on both the Lenovo sender and the Chromebook receiver.
# Usage:
#   sh usm-diag.sh            # one-shot report
#   sh usm-diag.sh --watch    # follow dmesg while plugging/unplugging the cable
#
# Some reads (dmesg) may require root depending on kernel.dmesg_restrict.

set -u

sec()  { printf '\n== %s ==\n' "$1"; }
say()  { printf '%s\n' "$*"; }
have() { command -v "$1" >/dev/null 2>&1; }
rd()   { if [ -r "$1" ]; then cat "$1" 2>/dev/null; else printf 'n/a'; fi; }

if [ "${1:-}" = "--watch" ]; then
  say "Plug/unplug the USB-C cable now. Ctrl-C to stop."
  exec dmesg -w
fi

sec "Identity"
say "host:   $(uname -n)"
say "arch:   $(uname -m)"
say "kernel: $(uname -r)"
if [ -r /etc/os-release ]; then
  # shellcheck disable=SC1091
  . /etc/os-release
  say "os:     ${PRETTY_NAME:-unknown}"
fi
if [ -r /sys/class/dmi/id/product_name ]; then
  say "dmi:    $(rd /sys/class/dmi/id/sys_vendor) $(rd /sys/class/dmi/id/product_name)"
fi
if [ -r /proc/device-tree/compatible ]; then
  say "dt:     $(tr '\0' ' ' < /proc/device-tree/compatible)"
fi

sec "USB host controllers"
if have lsusb; then
  lsusb -t 2>/dev/null || say "lsusb -t failed"
else
  say "lsusb not installed (install usbutils)"
fi
if have lspci; then
  lspci -nn 2>/dev/null | grep -i usb || say "no PCI USB controllers"
fi

sec "UDC / gadget"
udc_count=0
if [ -d /sys/class/udc ]; then
  udc_count=$(ls -1 /sys/class/udc 2>/dev/null | wc -l)
  say "udc entries: $udc_count"
  ls -1 /sys/class/udc 2>/dev/null | sed 's/^/  /'
else
  say "/sys/class/udc: missing"
fi
if [ -d /sys/kernel/config ]; then
  say "configfs: $(ls -1 /sys/kernel/config 2>/dev/null | wc -l) entries"
else
  say "configfs: missing"
fi
say "gadget modules:"
if have lsmod && lsmod 2>/dev/null | grep -Ei 'dwc3|mtu3|musb|libcomposite|usb_f_' >/dev/null; then
  lsmod | grep -Ei 'dwc3|mtu3|musb|libcomposite|usb_f_'
else
  say "  none"
fi
if [ -r /proc/config.gz ]; then
  say "kernel gadget config:"
  zcat /proc/config.gz 2>/dev/null \
    | grep -E '^CONFIG_USB_(GADGET|CONFIGFS|MTU3|DWC3|F_NCM|F_ECM|F_RNDIS)' \
    || say "  no gadget options"
  say "  (kernel support only; a hardware UDC must still appear in /sys/class/udc)"
fi

sec "Type-C / PD / role switch"
if [ -d /sys/class/typec ]; then
  for p in /sys/class/typec/port*; do
    [ -e "$p" ] || continue
    say "$(basename "$p"): data_role=$(rd "$p/data_role") power_role=$(rd "$p/power_role")"
  done
else
  say "no /sys/class/typec"
fi
if [ -d /sys/class/usb_role ]; then
  say "usb_role switches:"
  ls -1 /sys/class/usb_role 2>/dev/null | sed 's/^/  /'
else
  say "no /sys/class/usb_role"
fi
say "platform USB drivers:"
if [ -d /sys/bus/platform/drivers ]; then
  ls -1 /sys/bus/platform/drivers 2>/dev/null | grep -Ei 'mtu3|dwc3|musb|xhci' || say "  none"
fi

sec "USB platform devices"
found=0
for d in /sys/bus/platform/devices/*usb* /sys/bus/platform/devices/*xhci* /sys/bus/platform/devices/*mtu3*; do
  [ -e "$d" ] || continue
  found=1
  c=""
  if [ -r "$d/of_node/compatible" ]; then
    c=$(tr '\0' ' ' < "$d/of_node/compatible")
  fi
  say "  $(basename "$d") ${c:+[$c]}"
done
[ "$found" -eq 1 ] || say "  none"

sec "Recent USB/PD kernel messages"
if dmesg >/dev/null 2>&1; then
  msgs=$(dmesg 2>/dev/null \
    | grep -Ei 'typec|ucsi|pd_message|cros_ec|mtu3|dwc3|gadget|new (high|super)-speed USB device' \
    | tail -25)
  if [ -n "$msgs" ]; then
    printf '%s\n' "$msgs"
  else
    say "  no matching messages"
  fi
else
  say "dmesg not readable (try as root or check kernel.dmesg_restrict)"
fi

sec "Attached USB devices"
if have lsusb; then lsusb 2>/dev/null; fi

sec "Result"
if [ "$udc_count" -gt 0 ]; then
  say "UDC_PRESENT=yes -> gadget mode may be possible; test configfs."
else
  say "UDC_PRESENT=no -> this machine can only act as a USB host."
fi
say "A UDC is necessary but not sufficient: the Type-C port must also be routed"
say "to it and the EC/role switch must allow device mode."
