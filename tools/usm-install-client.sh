#!/usr/bin/env bash
# Install the USM receiver on the ASUS Chromebook CM1406 (Arch Linux ARM).
#
# Run as the normal user from the project root:
#   ./tools/usm-install-client.sh
#
# It asks for sudo only to install packages and the binary. The receiver
# itself never needs root.

set -eu

say() { printf '\n== %s ==\n' "$*"; }

say "Packages"
if command -v pacman >/dev/null 2>&1; then
  sudo pacman -S --needed \
    gstreamer gst-plugins-base gst-plugins-good gst-plugins-bad \
    v4l-utils wayland-utils
else
  echo "pacman not found — install the GStreamer packages by hand" >&2
  exit 1
fi

say "Device permissions"
if ! id -nG | tr ' ' '\n' | grep -qx video; then
  echo "adding the current user to the 'video' and 'render' groups"
  sudo usermod -aG video,render "$(id -un)"
  echo "log out and back in for this to take effect"
fi
ls -l /dev/video5 /dev/dri/renderD128 2>&1 || true

say "Build"
if ! command -v cargo >/dev/null 2>&1; then
  echo "cargo is missing. Install Rust with:"
  echo "  curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh"
  echo "then re-run this script."
  exit 1
fi
cargo build --release --bin usm-client

say "Install"
sudo install -Dm755 target/release/usm-client /usr/local/bin/usm-client
command -v usm-client

say "Done"
echo "Run the phase 2 probe first:"
echo "  ./tools/usm-recv-probe.sh"
echo "then start the receiver:"
echo "  usm-client --host <lenovo-ip>:47800"
