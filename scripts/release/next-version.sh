#!/usr/bin/env bash
# Prints the next release tag: the highest vX.Y.Z tag, bumped by $1 (patch,
# minor or major). The tags are the source of truth for the version. Each one
# sits on a release commit just off master (see tag-release.sh), so it is not
# reachable from master and `git describe` would not find it.
set -euo pipefail

bump="${1:-}"
last=$(git tag --list 'v*' --sort=-v:refname | grep -E '^v[0-9]+\.[0-9]+\.[0-9]+$' | head -n1 || true)
if [[ -z "$last" ]]; then
  echo "error: no vX.Y.Z tag" >&2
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
