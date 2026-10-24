#!/usr/bin/env bash
# Prepares a Linux runner for building: system libraries for winit/wgpu/rfd,
# the mingw cross linker for Windows, and a rustup toolchain.
#
# Works on Debian/Ubuntu (apt, e.g. the default Forgejo runner container) and
# Fedora (dnf, e.g. a runner in host mode). Uses sudo when not root; that has
# to work without a password prompt (`sudo -n`).
set -euo pipefail

if [ "$(id -u)" -eq 0 ]; then
  SUDO=()
elif command -v sudo >/dev/null; then
  SUDO=(sudo -n)
else
  echo "::error::Not root and no sudo available; can't install build dependencies." >&2
  exit 1
fi

if command -v apt-get >/dev/null; then
  export DEBIAN_FRONTEND=noninteractive
  "${SUDO[@]}" apt-get -qq update
  "${SUDO[@]}" apt-get install -y -qq --no-install-recommends \
    build-essential pkg-config curl ca-certificates git zip jq \
    libgtk-3-dev libxkbcommon-dev libwayland-dev \
    gcc-mingw-w64-x86-64
elif command -v dnf >/dev/null; then
  "${SUDO[@]}" dnf install -y -q \
    gcc gcc-c++ make pkgconf-pkg-config curl ca-certificates git zip jq \
    gtk3-devel libxkbcommon-devel wayland-devel \
    mingw64-gcc mingw64-winpthreads-static
else
  echo "::error::Unsupported distro: need apt-get or dnf." >&2
  exit 1
fi

if ! command -v rustup >/dev/null && [ ! -x "$HOME/.cargo/bin/rustup" ]; then
  curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal --component rustfmt,clippy
fi
export PATH="$HOME/.cargo/bin:$PATH"
rustup component add rustfmt clippy
rustup target add x86_64-pc-windows-gnu

# Make cargo available to later steps.
echo "$HOME/.cargo/bin" >> "${FORGEJO_PATH:-$GITHUB_PATH}"
