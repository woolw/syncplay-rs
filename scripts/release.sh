#!/usr/bin/env bash
# Cut a release with every version in sync.
#
#   scripts/release.sh 0.2.0          # bump, check, commit, tag
#   scripts/release.sh 0.2.0 --push   # ...and push branch + tag (triggers the release workflow)
#
# Cargo.toml is the single source of truth: Cargo.lock is refreshed from it,
# the flake reads it (lib.importTOML), the release workflow refuses tags that
# don't match it, and `syncplay-rs --version` / the macOS Info.plist use it.
# Run inside `nix develop` (or anywhere with cargo and nix).
set -euo pipefail

die() { echo "error: $*" >&2; exit 1; }

[ $# -ge 1 ] || die "usage: $0 <version> [--push]"
version="${1#v}"
push="${2:-}"
[[ "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+([-+][0-9A-Za-z.-]+)?$ ]] || die "'$version' isn't a semver version like 1.2.3"

cd "$(git rev-parse --show-toplevel)"
[ -z "$(git status --porcelain)" ] || die "working tree has uncommitted changes"
git rev-parse -q --verify "refs/tags/v$version" >/dev/null && die "tag v$version already exists"

current="$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)"
if [ "$current" != "$version" ]; then
  # Only the [package] version (the first `version =` line).
  perl -0pi -e "s/^version = \"\Q$current\E\"/version = \"$version\"/m" Cargo.toml
  cargo update --workspace --offline --quiet
fi

lock="$(sed -n '/^name = "syncplay-rs"$/{n;s/^version = "\(.*\)"/\1/p;}' Cargo.lock)"
[ "$lock" = "$version" ] || die "Cargo.lock says $lock, expected $version"

system="$(nix eval --impure --raw --expr builtins.currentSystem)"
git add Cargo.toml Cargo.lock
flake="$(nix eval --raw ".#packages.$system.default.version")"
[ "$flake" = "$version" ] || die "flake reports $flake, expected $version"

cargo test --locked --quiet

if ! git diff --cached --quiet; then
  git commit -q -m "Release v$version"
fi
git tag -a "v$version" -m "syncplay-rs v$version"
echo "Tagged v$version (Cargo.toml, Cargo.lock and flake all at $version)."

if [ "$push" = "--push" ]; then
  git push && git push origin "v$version"
else
  echo "Push with: git push && git push origin v$version"
fi
