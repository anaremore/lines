#!/usr/bin/env bash
# Sign a release's executable for in-app updates (decision 0031) and write its `update.json`.
#
#   MINISIGN=<minisign 0.12> UPDATE_SIGNING_KEY=<secret key file contents> \
#   UPDATE_SIGNING_PASSWORD=<password> sign-update.sh <exe> <version> <target> <url> <out dir>
#
# Writes <out dir>/<exe name>.minisig and <out dir>/update.json. The trusted comment is exactly
# what the app requires (`update::manifest::trusted_comment`).
#
# This runs with the signing key, so it runs nothing the build produced: only bash, coreutils,
# jq and the pinned minisign. The executable is read, never run. The key and password reach
# minisign through pipes: they are never on disk, in an argument or in a child's environment.
set -euo pipefail

key=${UPDATE_SIGNING_KEY:-}
password=${UPDATE_SIGNING_PASSWORD:-}
unset UPDATE_SIGNING_KEY UPDATE_SIGNING_PASSWORD

fail() {
  echo "sign-update: $*" >&2
  exit 1
}

[ $# -eq 5 ] || fail "usage: sign-update.sh <exe> <version> <target> <url> <out dir>"
exe=$1 version=${2#v} target=$3 url=$4 out=$5
[ -n "$key" ] || fail "UPDATE_SIGNING_KEY is not set"
[ -x "${MINISIGN:-}" ] || fail "MINISIGN doesn't name a program"
[ -f "$exe" ] && [ -s "$exe" ] || fail "$exe: missing or empty"
[[ $version =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || fail "$version: expected MAJOR.MINOR.PATCH"

mkdir -p -- "$out"
sig="$out/$(basename -- "$exe").minisig"
comment="lines $version public pre-release $target"

printf '%s\n' "$password" |
  "$MINISIGN" -S -s <(printf '%s\n' "$key") -m "$exe" -x "$sig" -t "$comment" >/dev/null ||
  fail "minisign couldn't sign $exe"
grep -qxF -- "trusted comment: $comment" "$sig" || fail "the signature names another release"

sha=$(sha256sum <"$exe" | cut -d' ' -f1)
jq -n --arg version "$version" --arg target "$target" --arg url "$url" --arg sha "$sha" \
  --rawfile signature "$sig" '{
    version: $version,
    channel: "pre-release",
    edition: "public",
    files: [{target: $target, url: $url, sha256: $sha, signature: $signature}]
  }' >"$out/update.json"

echo "signed $exe ($sha) as \"$comment\""
