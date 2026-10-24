#!/usr/bin/env bash
# Release helper for the Forgejo API (needs bash, curl, python3).
#
#   release-assets.sh check  TAG                 # prints "complete" if the release
#                                                # already has Linux + Windows assets
#   release-assets.sh upload TAG DIR [NOTES]     # create the release if missing,
#                                                # then upload every file in DIR
#
# Uploads replace assets with the same name, so re-running is safe. Notes are
# only written to a release that is new or has an empty description, so notes
# you wrote in the web UI are kept.
#
# Env: RELEASE_TOKEN (job token is fine), FORGEJO_/GITHUB_SERVER_URL, _REPOSITORY.
set -euo pipefail

die() { echo "::error::$*" >&2; exit 1; }

cmd="${1:-}"
tag="${2:-}"
[ -n "$cmd" ] && [ -n "$tag" ] || die "usage: $0 check|upload TAG [DIR [NOTES]]"
server="${FORGEJO_SERVER_URL:-${GITHUB_SERVER_URL:-}}"
repo="${FORGEJO_REPOSITORY:-${GITHUB_REPOSITORY:-}}"
[ -n "$server" ] && [ -n "$repo" ] || die "server URL / repository not set"
token="${RELEASE_TOKEN:-}"
[ -n "$token" ] || die "RELEASE_TOKEN is not set"
api="$server/api/v1/repos/$repo"
auth=(-H "Authorization: token $token")
tmp="$(mktemp)"
trap 'rm -f "$tmp"' EXIT

# Fetches the release for $tag into $tmp; returns the HTTP status.
get_release() {
  curl -sS -o "$tmp" -w '%{http_code}' "${auth[@]}" "$api/releases/tags/$tag"
}

field() { python3 -c "import json,sys; d=json.load(open(sys.argv[1])); print($1)" "$tmp"; }

case "$cmd" in
  check)
    status="$(get_release)"
    if [ "$status" = 200 ] && [ "$(field 'all(any(a["name"].endswith(s) for a in d.get("assets") or []) for s in ("-x86_64-linux.tar.gz", "-x86_64-windows.zip"))')" = True ]; then
      echo complete
    else
      echo incomplete
    fi
    ;;

  upload)
    dir="${3:-}"
    notes="${4:-}"
    [ -d "$dir" ] || die "no such directory: $dir"
    status="$(get_release)"
    if [ "$status" = 404 ]; then
      payload="$(TAG="$tag" NOTES="$notes" python3 -c '
import json, os
notes = os.environ["NOTES"]
body = open(notes).read() if notes else ""
tag = os.environ["TAG"]
print(json.dumps({"tag_name": tag, "name": tag, "body": body, "draft": False, "prerelease": "-" in tag}))')"
      curl -fsS "${auth[@]}" -H "Content-Type: application/json" -d "$payload" -o "$tmp" "$api/releases"
      echo "Created release $tag"
    elif [ "$status" = 200 ]; then
      echo "Release $tag exists; adding assets to it"
      if [ -n "$notes" ] && [ -z "$(field 'd.get("body") or ""')" ]; then
        id="$(field 'd["id"]')"
        payload="$(NOTES="$notes" python3 -c 'import json, os; print(json.dumps({"body": open(os.environ["NOTES"]).read()}))')"
        curl -fsS "${auth[@]}" -X PATCH -H "Content-Type: application/json" -d "$payload" -o /dev/null "$api/releases/$id"
        echo "Filled in the empty release notes"
      fi
    else
      die "looking up release $tag failed (HTTP $status): $(cat "$tmp")"
    fi

    id="$(field 'd["id"]')"
    for f in "$dir"/*; do
      [ -f "$f" ] || continue
      name="$(basename "$f")"
      existing="$(NAME="$name" python3 -c '
import json, os, sys
d = json.load(open(sys.argv[1]))
print(next((str(a["id"]) for a in d.get("assets") or [] if a["name"] == os.environ["NAME"]), ""))' "$tmp")"
      if [ -n "$existing" ]; then
        curl -fsS "${auth[@]}" -X DELETE -o /dev/null "$api/releases/$id/assets/$existing"
        echo "Replacing $name"
      fi
      curl -fsS "${auth[@]}" -X POST -F "attachment=@$f" -o /dev/null "$api/releases/$id/assets?name=$name"
      echo "Uploaded $name"
    done
    ;;

  *) die "unknown command: $cmd" ;;
esac
