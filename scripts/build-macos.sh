#!/usr/bin/env bash
# Build the macOS release asset on a Mac: a universal (Apple Silicon + Intel),
# ad-hoc signed Syncplay-rs.app, zipped, with a .sha256 next to it.
#
#   scripts/build-macos.sh              # build into dist/macos/
#   scripts/build-macos.sh --upload     # ...and attach it to the matching release
#   scripts/build-macos.sh --src DIR --out DIR   # (used by CI)
#
# Uses Apple's toolchain via rustup, NOT Nix: run it outside `nix develop`.
# A Nix-linked binary references /nix/store and wouldn't run on other Macs,
# so the script refuses to package one.
#
# --upload needs a Forgejo access token with write:repository scope
# (Settings -> Applications -> Access tokens), from FORGEJO_TOKEN,
# ~/.config/syncplay-rs/forgejo-token or the Keychain item "syncplay-rs-forgejo",
# and HEAD must be
# the release tag (v<version from Cargo.toml>), so the binary matches the release.
set -euo pipefail

die() { echo "error: $*" >&2; exit 1; }

here="$(cd "$(dirname "$0")/.." && pwd)"
src="$here"
out=""
upload=0
while [ $# -gt 0 ]; do
  case "$1" in
    --upload) upload=1 ;;
    --src) src="$(cd "$2" && pwd)"; shift ;;
    --out) out="$2"; shift ;;
    -h | --help) sed -n '2,16p' "$0"; exit 0 ;;
    *) die "unknown argument: $1" ;;
  esac
  shift
done
[ "$(uname -s)" = Darwin ] || die "this only works on macOS"
out="${out:-$src/dist/macos}"

version="$(sed -n 's/^version = "\(.*\)"/\1/p' "$src/Cargo.toml" | head -1)"
tag="v$version"

if [ "$upload" = 1 ]; then
  # Same lookup as scripts/release.sh: env, token file, then the Keychain.
  token_file="${XDG_CONFIG_HOME:-$HOME/.config}/syncplay-rs/forgejo-token"
  if [ -z "${FORGEJO_TOKEN:-}" ] && [ -r "$token_file" ]; then
    FORGEJO_TOKEN="$(tr -d '[:space:]' <"$token_file")"
  fi
  if [ -z "${FORGEJO_TOKEN:-}" ]; then
    FORGEJO_TOKEN="$(security find-generic-password -a "${USER:-$(id -un)}" -s syncplay-rs-forgejo -w 2>/dev/null || true)"
  fi
  [ -n "${FORGEJO_TOKEN:-}" ] || die "no token: set FORGEJO_TOKEN, write it to $token_file, or store it in the Keychain: security add-generic-password -a \"\$USER\" -s syncplay-rs-forgejo -w"
  head_tags="$(git -C "$src" tag --points-at HEAD)"
  printf '%s\n' "$head_tags" | grep -qx "$tag" || die "HEAD isn't tagged $tag; check out the release first: git checkout $tag"
fi

# rustup's cargo + Apple's clang, even if a Nix profile or dev shell is active.
export PATH="$HOME/.cargo/bin:$PATH"
command -v rustup >/dev/null || die "rustup not found (https://rustup.rs)"
export CC=/usr/bin/clang
export CARGO_TARGET_AARCH64_APPLE_DARWIN_LINKER=/usr/bin/clang
export CARGO_TARGET_X86_64_APPLE_DARWIN_LINKER=/usr/bin/clang
export MACOSX_DEPLOYMENT_TARGET=11.0
unset SDKROOT NIX_LDFLAGS NIX_CFLAGS_COMPILE

rustup target add aarch64-apple-darwin x86_64-apple-darwin >/dev/null
for target in aarch64-apple-darwin x86_64-apple-darwin; do
  echo "Building ${target}..."
  cargo build --manifest-path "$src/Cargo.toml" --locked --release --target "$target"
done

work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
bin="$work/syncplay-rs"
lipo -create -output "$bin" \
  "$src/target/aarch64-apple-darwin/release/syncplay-rs" \
  "$src/target/x86_64-apple-darwin/release/syncplay-rs"
if otool -L "$bin" | grep -q /nix/store; then
  otool -L "$bin"
  die "the binary links against /nix/store and wouldn't run on other Macs; run this outside nix develop"
fi

app="$work/Syncplay-rs.app"
mkdir -p "$app/Contents/MacOS"
cp "$bin" "$app/Contents/MacOS/syncplay-rs"
cat > "$app/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleName</key><string>Syncplay-rs</string>
  <key>CFBundleIdentifier</key><string>rs.syncplay.client</string>
  <key>CFBundleExecutable</key><string>syncplay-rs</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>$version</string>
  <key>CFBundleVersion</key><string>$version</string>
  <key>LSMinimumSystemVersion</key><string>11.0</string>
  <key>NSHighResolutionCapable</key><true/>
</dict>
</plist>
PLIST
plutil -lint "$app/Contents/Info.plist" >/dev/null
# Ad-hoc signature: required on Apple Silicon, no developer account needed.
codesign --force --deep --sign - "$app"
codesign --verify "$app"

mkdir -p "$out"
zip_name="syncplay-rs-$tag-macos-universal.zip"
rm -f "$out/$zip_name" "$out/$zip_name.sha256"
ditto -c -k --keepParent "$app" "$out/$zip_name"
(cd "$out" && shasum -a 256 "$zip_name" > "$zip_name.sha256")
# Only this build's files get uploaded, never leftovers from other versions.
mkdir -p "$work/upload"
cp "$out/$zip_name" "$out/$zip_name.sha256" "$work/upload/"
echo "Built $out/$zip_name ($(lipo -archs "$bin"))"

if [ "$upload" = 1 ]; then
  remote="$(git -C "$src" remote get-url origin)"
  # ssh://git@host:port/owner/repo.git or https://host/owner/repo.git -> https://host + owner/repo
  host="$(printf '%s' "$remote" | sed -E 's#^[a-z+]+://([^@/]+@)?([^:/]+).*#\2#; s#^[^@]+@([^:]+):.*#\1#')"
  repo="$(printf '%s' "$remote" | sed -E 's#^[a-z+]+://[^/]+/##; s#^[^@]+@[^:]+:##; s#\.git$##')"
  FORGEJO_SERVER_URL="${FORGEJO_SERVER_URL:-https://$host}" FORGEJO_REPOSITORY="$repo" RELEASE_TOKEN="$FORGEJO_TOKEN" \
    bash "$here/.forgejo/scripts/release-assets.sh" upload "$tag" "$work/upload"
fi
