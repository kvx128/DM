#!/bin/sh
# Downloads files of a published release, for testing them:
#
#   TAG=latest sh scripts/test/fetch-release.sh DIR NAME...
#
# TAG is "latest" or a tag such as v0.1.0; GITHUB_SERVER_URL and GITHUB_REPOSITORY
# say which repository (GitHub Actions sets them).
set -eu
dir=$1; shift
repo="${GITHUB_SERVER_URL:-https://github.com}/${GITHUB_REPOSITORY:-kvx128/DM}"
case "${TAG:-latest}" in
  latest) base="$repo/releases/latest/download" ;;
  *) base="$repo/releases/download/$TAG" ;;
esac
mkdir -p "$dir"
for name in "$@"; do
  echo "$base/$name"
  curl -fsSL -o "$dir/$name" "$base/$name"
done
ls -l "$dir"
