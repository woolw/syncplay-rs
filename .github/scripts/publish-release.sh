#!/usr/bin/env bash
# Creates the GitHub release for TAG if it's missing and attaches every file
# in DIR to it (needs gh, logged in or with GH_TOKEN set).
#
#   publish-release.sh TAG DIR [NOTES_FILE]
#
# Files replace ones of the same name, so re-running is safe. Notes are only
# written to a release that is new or has an empty description, so notes
# written in the web UI are kept. A tag with a dash (v0.2.0-rc1) makes a
# pre-release. Plain bash 3, so it also runs with macOS's /bin/bash.
set -euo pipefail

die() { echo "error: $*" >&2; exit 1; }

tag="${1:-}"
dir="${2:-}"
notes="${3:-}"
[ -n "$tag" ] && [ -d "$dir" ] || die "usage: $0 TAG DIR [NOTES_FILE]"
[ -z "$notes" ] || [ -f "$notes" ] || die "no such notes file: $notes"
command -v gh >/dev/null || die "gh not found"

if ! gh release view "$tag" >/dev/null 2>&1; then
  args=(--verify-tag --title "$tag")
  case "$tag" in *-*) args+=(--prerelease) ;; esac
  if [ -n "$notes" ]; then args+=(--notes-file "$notes"); else args+=(--notes ""); fi
  # Someone else (CI and a Mac at once) may have created it meanwhile.
  gh release create "$tag" "${args[@]}" || gh release view "$tag" >/dev/null
elif [ -n "$notes" ] && [ -z "$(gh release view "$tag" --json body --jq .body)" ]; then
  gh release edit "$tag" --notes-file "$notes"
fi
gh release upload "$tag" "$dir"/* --clobber
