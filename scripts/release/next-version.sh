#!/usr/bin/env bash
# Prints the next release tag: the latest vX.Y.Z tag reachable from HEAD,
# bumped by $1 (patch, minor or major). The tags are the source of truth for
# the version; Cargo.toml and package.json on master are not bumped.
set -euo pipefail

bump="${1:-}"
last=$(git describe --tags --abbrev=0 --match 'v[0-9]*.[0-9]*.[0-9]*' 2>/dev/null || true)
if [[ -z "$last" ]]; then
  echo "error: no vX.Y.Z tag reachable from HEAD" >&2
  exit 1
fi
if [[ ! "$last" =~ ^v([0-9]+)\.([0-9]+)\.([0-9]+)$ ]]; then
  echo "error: latest tag $last is not vX.Y.Z" >&2
  exit 1
fi
major=${BASH_REMATCH[1]} minor=${BASH_REMATCH[2]} patch=${BASH_REMATCH[3]}

case "$bump" in
  major) echo "v$((major + 1)).0.0" ;;
  minor) echo "v$major.$((minor + 1)).0" ;;
  patch) echo "v$major.$minor.$((patch + 1))" ;;
  *) echo "error: bump must be patch, minor or major, got '$bump'" >&2; exit 2 ;;
esac
