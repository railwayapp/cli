#!/usr/bin/env bash
# Prints the highest vX.Y.Z release tag, or nothing if there is none. Release
# tags sit on a version-only commit just off master (tag-release.sh), so they
# are not reachable from master and `git describe` would keep returning the
# last tag made before that. `git log <tag>..HEAD` still lists exactly the
# master commits since that release, because the tag's parent is on master.
set -euo pipefail
git tag --list 'v*' --sort=-v:refname | grep -E '^v[0-9]+\.[0-9]+\.[0-9]+$' | head -n1 || true
