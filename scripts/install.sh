#!/bin/sh
# Installs syncplay-rs from its GitHub releases. After that it updates itself
# (the "Update to X" button, or `syncplay-rs --update`), but running this
# again also updates an install made by this script; it does nothing if
# you're current.
#
#   curl -fsSL https://raw.githubusercontent.com/woolw/syncplay-rs/main/scripts/install.sh | sh
#   sh install.sh [--version vX.Y.Z] [--force] [--uninstall]
#
#   --version TAG   install that release instead of the latest
#   --force         reinstall even if that version is already installed
#   --uninstall     remove what this script installed
#
# Linux (x86_64): the binary goes to ~/.local/bin/syncplay-rs, plus a menu
#   entry in ~/.local/share/applications. Needs mpv, GTK3, libxkbcommon and
#   Vulkan or GL from your distribution.
# macOS: Syncplay-rs.app goes to ~/Applications (or stays in /Applications if
#   it's already there), with ~/.local/bin/syncplay-rs linked to it for use
#   from a terminal (ani-cli etc.).
# Set SYNCPLAY_RS_BIN_DIR to use another directory than ~/.local/bin.
#
# Downloads are checked against the release's SHA256SUMS. On NixOS, or with
# Nix in general, use the flake instead (see the README).
set -eu

repo="woolw/syncplay-rs"
bin_dir="${SYNCPLAY_RS_BIN_DIR:-$HOME/.local/bin}"
apps_dir="${XDG_DATA_HOME:-$HOME/.local/share}/applications"

die() { echo "error: $*" >&2; exit 1; }
say() { echo "==> $*"; }

want=""
force=0
uninstall=0
while [ $# -gt 0 ]; do
  case "$1" in
    --version) [ $# -ge 2 ] || die "--version needs a tag, e.g. v0.3.3"; want="$2"; shift ;;
    --version=*) want="${1#--version=}" ;;
    --force) force=1 ;;
    --uninstall) uninstall=1 ;;
    -h | --help) sed -n '/^set -eu/q;2,$s/^# \{0,1\}//p' "$0"; exit 0 ;;
    *) die "unknown argument: $1 (see --help)" ;;
  esac
  shift
done
case "$want" in "" | v*) ;; *) want="v$want" ;; esac

os="$(uname -s)"
arch="$(uname -m)"
case "$os" in
  Linux)
    [ "$arch" = x86_64 ] || die "there are no release builds for Linux on $arch; use the Nix flake or build from source (see the README)"
    asset_suffix="x86_64-linux.tar.gz"
    ;;
  Darwin)
    asset_suffix="macos-universal.zip"
    if [ -d "/Applications/Syncplay-rs.app" ]; then
      app_dir="/Applications"
    else
      app_dir="$HOME/Applications"
    fi
    app="$app_dir/Syncplay-rs.app"
    ;;
  *) die "this script is for Linux and macOS; on Windows use scripts/install.ps1" ;;
esac

if [ "$uninstall" = 1 ]; then
  if [ "$os" = Darwin ]; then
    rm -rf "$app"
    [ -L "$bin_dir/syncplay-rs" ] && rm -f "$bin_dir/syncplay-rs"
  else
    rm -f "$bin_dir/syncplay-rs" "$apps_dir/syncplay-rs.desktop"
  fi
  echo "Removed syncplay-rs. Your settings in syncplay.ini are untouched."
  exit 0
fi

command -v curl >/dev/null || die "curl is needed"
if command -v sha256sum >/dev/null; then
  sha256() { sha256sum "$1" | cut -d' ' -f1; }
elif command -v shasum >/dev/null; then
  sha256() { shasum -a 256 "$1" | cut -d' ' -f1; }
else
  die "sha256sum or shasum is needed to check the download"
fi

# The latest release: github.com/<repo>/releases/latest redirects to its tag
# (no API call, so no rate limit).
if [ -z "$want" ]; then
  url="$(curl -fsSLI -o /dev/null -w '%{url_effective}' "https://github.com/$repo/releases/latest")" \
    || die "couldn't reach GitHub to find the latest release"
  want="${url##*/}"
  case "$want" in v[0-9]*) ;; *) die "couldn't tell the latest release from $url" ;; esac
fi
version="${want#v}"

installed=""
if [ "$os" = Darwin ]; then
  plist="$app/Contents/Info.plist"
  [ -f "$plist" ] && installed="$(sed -n '/CFBundleShortVersionString/{s/.*<string>\(.*\)<\/string>.*/\1/p;q;}' "$plist")"
elif [ -x "$bin_dir/syncplay-rs" ]; then
  installed="$("$bin_dir/syncplay-rs" --version 2>/dev/null | sed -n 's/^syncplay-rs //p')" || installed=""
fi
if [ "$installed" = "$version" ] && [ "$force" = 0 ]; then
  echo "syncplay-rs $version is already installed and current."
  exit 0
fi
if [ "$os" = Linux ] && [ -e /etc/NIXOS ] && [ "$force" = 0 ]; then
  die "release binaries don't run on NixOS; install the flake instead (see the README), or pass --force"
fi

if [ -n "$installed" ]; then
  say "Updating syncplay-rs $installed -> $version"
else
  say "Installing syncplay-rs $version"
fi

work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
asset="syncplay-rs-$want-$asset_suffix"
base="https://github.com/$repo/releases/download/$want"
curl -fSL --progress-bar -o "$work/$asset" "$base/$asset" \
  || die "couldn't download $asset (does release $want exist and have binaries yet?)"
curl -fsSL -o "$work/SHA256SUMS" "$base/SHA256SUMS" || die "couldn't download SHA256SUMS for $want"
expected="$(awk -v f="$asset" '$2 == f || $2 == "*" f { print $1 }' "$work/SHA256SUMS")"
[ -n "$expected" ] || die "$asset isn't listed in the release's SHA256SUMS"
[ "$(sha256 "$work/$asset")" = "$expected" ] || die "checksum mismatch for $asset; not installing it"

mkdir -p "$bin_dir"
if [ "$os" = Darwin ]; then
  ditto -x -k "$work/$asset" "$work/unpacked"
  [ -d "$work/unpacked/Syncplay-rs.app" ] || die "the download doesn't contain Syncplay-rs.app"
  # Downloaded with curl, so it has no quarantine flag; clear it anyway.
  xattr -dr com.apple.quarantine "$work/unpacked/Syncplay-rs.app" 2>/dev/null || true
  mkdir -p "$app_dir"
  rm -rf "$app.old"
  [ -d "$app" ] && mv "$app" "$app.old"
  mv "$work/unpacked/Syncplay-rs.app" "$app"
  rm -rf "$app.old"
  ln -sf "$app/Contents/MacOS/syncplay-rs" "$bin_dir/syncplay-rs"
  say "Installed $app"
else
  tar -xzf "$work/$asset" -C "$work"
  new="$work/syncplay-rs-$want-x86_64-linux/syncplay-rs"
  [ -f "$new" ] || die "the download doesn't contain the syncplay-rs binary"
  # Copy next to the target, then rename: safe while syncplay-rs is running.
  cp "$new" "$bin_dir/.syncplay-rs.new"
  chmod 755 "$bin_dir/.syncplay-rs.new"
  mv -f "$bin_dir/.syncplay-rs.new" "$bin_dir/syncplay-rs"
  mkdir -p "$apps_dir"
  cat > "$apps_dir/syncplay-rs.desktop" <<EOF
[Desktop Entry]
Type=Application
Name=Syncplay-rs
GenericName=Synchronised video playback
Comment=Watch videos in sync with friends (Syncplay client)
Exec=$bin_dir/syncplay-rs
Icon=video-x-generic
Categories=AudioVideo;Video;Network;
EOF
  say "Installed $bin_dir/syncplay-rs"
fi

case ":$PATH:" in
  *":$bin_dir:"*) ;;
  *) echo "Note: $bin_dir isn't on your PATH; add it to run syncplay-rs from a terminal." ;;
esac
other="$(command -v syncplay-rs 2>/dev/null || true)"
if [ -n "$other" ] && [ "$other" != "$bin_dir/syncplay-rs" ]; then
  echo "Note: 'syncplay-rs' on your PATH is $other, which comes before this install."
fi
command -v mpv >/dev/null || echo "Note: mpv isn't on your PATH; install it, or set playerpath in syncplay.ini."
echo "Done. Run this script again any time to update."
