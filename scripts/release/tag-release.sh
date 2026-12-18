#!/usr/bin/env bash
# Tags a release of the master commit at HEAD: makes one commit on top of it
# that only sets the version (Cargo.toml, Cargo.lock, package.json), tags that
# commit and pushes the tag. Master itself never gets the commit, so nothing
# is pushed to it. The tag's source archive carries the right version, which
# Homebrew and other source builds rely on. release.yml checks the tag is
# exactly this: a parent on master plus the version and nothing else.
#
#   tag-release.sh <patch|minor|major>    prints the tag it pushed
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
tag=$("$here/next-version.sh" "$1")
version="${tag#v}"
base=$(git rev-parse HEAD)

"$here/set-version.sh" "$version" >&2
git -c user.name="github-actions[bot]" \
    -c user.email="41898282+github-actions[bot]@users.noreply.github.com" \
    commit -q -m "chore: Release $tag" -- Cargo.toml Cargo.lock package.json
git tag "$tag"
git push -q origin "refs/tags/$tag"
echo "tagged $tag on $(git rev-parse HEAD) (parent $base on master)" >&2
echo "$tag"
