#!/usr/bin/env bash
# One-shot release with every version in sync:
#
#   scripts/release.sh 0.2.0              # bump, test, tag, push
#   scripts/release.sh 0.2.0 --no-push    # everything up to the local commit + tag
#
# 1. Bumps Cargo.toml (the single version source), refreshes Cargo.lock, checks
#    the flake reports the same version, runs the tests (in the Nix dev shell).
# 2. Commits "Release vX.Y.Z", tags vX.Y.Z and pushes both. The release workflow
#    then builds Linux, Windows and macOS and attaches them to the release.
#
# Run it from a normal shell (it enters `nix develop` itself where needed).
set -euo pipefail

die() { echo "error: $*" >&2; exit 1; }
step() { printf '\n==> %s\n' "$*"; }

[ $# -ge 1 ] || die "usage: $0 <version> [--no-push]"
version="${1#v}"
push=1
[ $# -le 2 ] || die "usage: $0 <version> [--no-push]"
case "${2:-}" in
  "") ;;
  --no-push) push=0 ;;
  *) die "unknown argument: $2 (usage: $0 <version> [--no-push])" ;;
esac
[[ "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+([-+][0-9A-Za-z.-]+)?$ ]] || die "'$version' isn't a semver version like 1.2.3"
tag="v$version"

root="$(git rev-parse --show-toplevel)"
cd "$root"
[ -z "$(git status --porcelain)" ] || die "working tree has uncommitted changes"
git rev-parse -q --verify "refs/tags/$tag" >/dev/null && die "tag $tag already exists"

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

step "Committing and tagging $tag"
trap - ERR
if ! git diff --cached --quiet; then
  git commit -q -m "Release $tag"
fi
git tag -a "$tag" -m "syncplay-rs $tag"

if [ "$push" = 0 ]; then
  echo "Tagged $tag locally. Push with: git push && git push origin $tag"
  exit 0
fi

step "Pushing"
git push
git push origin "$tag"
echo "The release workflow is now building Linux, Windows and macOS for $tag."

step "Done: https://github.com/woolw/syncplay-rs/releases/tag/$tag"
