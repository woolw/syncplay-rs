#!/usr/bin/env bash
# One-shot release with every version in sync:
#
#   scripts/release.sh 0.2.0              # bump, test, tag, push (+ macOS app on a Mac)
#   scripts/release.sh 0.2.0 --no-push    # everything up to the local commit + tag
#
# 1. Bumps Cargo.toml (the single version source), refreshes Cargo.lock, checks
#    the flake reports the same version, runs the tests (in the Nix dev shell).
# 2. On a Mac: builds the universal macOS app (scripts/build-macos.sh, with
#    Apple's toolchain) before anything is published, so a failed build stops here.
# 3. Commits "Release vX.Y.Z", tags vX.Y.Z and pushes both. The release workflow
#    then builds Linux + Windows and attaches them to the release.
# 4. On a Mac: attaches the macOS zip to that release. Needs a Forgejo access
#    token with write:repository scope, taken from (first match):
#      - FORGEJO_TOKEN
#      - ~/.config/syncplay-rs/forgejo-token
#      - the macOS Keychain, item "syncplay-rs-forgejo"; store it once with
#          security add-generic-password -a "$USER" -s syncplay-rs-forgejo -w
#        (prompts for the token, so it stays out of your shell history)
#    Without one only this step is skipped.
#
# Run it from a normal shell (it enters `nix develop` itself where needed).
set -euo pipefail

die() { echo "error: $*" >&2; exit 1; }
step() { printf '\n==> %s\n' "$*"; }

[ $# -ge 1 ] || die "usage: $0 <version> [--no-push]"
version="${1#v}"
push=1
[ "${2:-}" = "--no-push" ] && push=0
[[ "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+([-+][0-9A-Za-z.-]+)?$ ]] || die "'$version' isn't a semver version like 1.2.3"
tag="v$version"

root="$(git rev-parse --show-toplevel)"
cd "$root"
[ -z "$(git status --porcelain)" ] || die "working tree has uncommitted changes"
git rev-parse -q --verify "refs/tags/$tag" >/dev/null && die "tag $tag already exists"

on_mac=0
[ "$(uname -s)" = Darwin ] && on_mac=1
token="${FORGEJO_TOKEN:-}"
token_file="${XDG_CONFIG_HOME:-$HOME/.config}/syncplay-rs/forgejo-token"
if [ -z "$token" ] && [ -r "$token_file" ]; then
  token="$(tr -d '[:space:]' <"$token_file")"
fi
if [ -z "$token" ] && [ "$on_mac" = 1 ]; then
  # Stored with: security add-generic-password -a "$USER" -s syncplay-rs-forgejo -w
  token="$(security find-generic-password -a "${USER:-$(id -un)}" -s syncplay-rs-forgejo -w 2>/dev/null || true)"
fi

step "Bumping to $version"
current="$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)"
if [ "$current" != "$version" ]; then
  # Only the [package] version (the first `version =` line).
  perl -0pi -e "s/^version = \"\Q$current\E\"/version = \"$version\"/m" Cargo.toml
fi
# If anything below fails, put Cargo.toml/Cargo.lock back.
restore() { git checkout -q -- Cargo.toml Cargo.lock 2>/dev/null || true; }
trap 'restore' ERR

nix develop -c cargo update --workspace --offline --quiet
lock="$(sed -n '/^name = "syncplay-rs"$/{n;s/^version = "\(.*\)"/\1/p;}' Cargo.lock)"
[ "$lock" = "$version" ] || die "Cargo.lock says $lock, expected $version"

git add Cargo.toml Cargo.lock
system="$(nix eval --impure --raw --expr builtins.currentSystem)"
flake="$(nix eval --raw ".#packages.$system.default.version")"
[ "$flake" = "$version" ] || die "flake reports $flake, expected $version"
echo "Cargo.toml, Cargo.lock and flake all at $version"

step "Running tests"
nix develop -c cargo test --locked --quiet

mac_zip=""
if [ "$on_mac" = 1 ]; then
  step "Building the macOS app"
  # Clean environment: Apple's toolchain via rustup, nothing from Nix.
  env -i HOME="$HOME" USER="${USER:-}" LANG="${LANG:-en_US.UTF-8}" \
    PATH="$HOME/.cargo/bin:/usr/bin:/bin:/usr/sbin:/sbin" \
    bash scripts/build-macos.sh
  mac_zip="dist/macos/syncplay-rs-$tag-macos-universal.zip"
  [ -f "$mac_zip" ] || die "macOS build didn't produce $mac_zip"
fi

step "Committing and tagging $tag"
trap - ERR
if ! git diff --cached --quiet; then
  git commit -q -m "Release $tag"
fi
git tag -a "$tag" -m "syncplay-rs $tag"

if [ "$push" = 0 ]; then
  echo "Tagged $tag locally. Push with: git push && git push origin $tag"
  [ -n "$mac_zip" ] && echo "Then attach the macOS app with: FORGEJO_TOKEN=... scripts/build-macos.sh --upload"
  exit 0
fi

step "Pushing"
git push
git push origin "$tag"
echo "The release workflow is now building Linux + Windows for $tag."

if [ -n "$mac_zip" ]; then
  step "Attaching the macOS app"
  if [ -z "$token" ]; then
    echo "No token (FORGEJO_TOKEN, $token_file or Keychain item syncplay-rs-forgejo), so the macOS app wasn't uploaded."
    echo "Upload it later with: git checkout $tag && FORGEJO_TOKEN=... scripts/build-macos.sh --upload"
    exit 0
  fi
  remote="$(git remote get-url origin)"
  host="$(printf '%s' "$remote" | sed -E 's#^[a-z+]+://([^@/]+@)?([^:/]+).*#\2#; s#^[^@]+@([^:]+):.*#\1#')"
  repo="$(printf '%s' "$remote" | sed -E 's#^[a-z+]+://[^/]+/##; s#^[^@]+@[^:]+:##; s#\.git$##')"
  upload="$(mktemp -d)"
  cp "$mac_zip" "$mac_zip.sha256" "$upload/"
  FORGEJO_SERVER_URL="${FORGEJO_SERVER_URL:-https://$host}" FORGEJO_REPOSITORY="$repo" RELEASE_TOKEN="$token" \
    bash .forgejo/scripts/release-assets.sh upload "$tag" "$upload"
  rm -rf "$upload"
fi

step "Done: ${FORGEJO_SERVER_URL:-https://${host:-git.woolw.dev}}/${repo:-woolw/syncplay-rs}/releases/tag/$tag"
