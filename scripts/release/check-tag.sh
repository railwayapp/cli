#!/usr/bin/env bash
# Refuses a release tag unless it is exactly what tag-release.sh makes: a
# vX.Y.Z tag on a commit whose parent is on master, and whose tree is that
# parent's tree with the version set to X.Y.Z and nothing else. So whatever
# ships was merged to master through railway-verify.
#
#   check-tag.sh <vX.Y.Z>    needs full history and origin/master
set -euo pipefail

tag="${1:-}"
fail() { echo "::error::$*" >&2; exit 1; }

[[ "$tag" =~ ^v[0-9]+\.[0-9]+\.[0-9]+$ ]] || fail "Tag must be vX.Y.Z, got '$tag'"
commit=$(git rev-parse -q --verify "refs/tags/$tag^{commit}") || fail "Tag $tag does not exist"
parent=$(git rev-parse -q --verify "$commit^1") || fail "Tag $tag has no parent"
[[ -z "$(git rev-list --no-walk --min-parents=2 "$commit")" ]] || fail "Tag $tag is a merge commit"
git merge-base --is-ancestor "$parent" origin/master || fail "The parent of $tag is not on master"

# Rebuild the release commit from its parent and compare trees.
here=$(cd "$(dirname "$0")" && pwd)
work=$(mktemp -d)
trap 'git worktree remove --force "$work" >/dev/null 2>&1 || true' EXIT
git worktree add -q --detach "$work" "$parent"
(cd "$work" && "$here/set-version.sh" "${tag#v}" >/dev/null && git add -A && git diff --cached --quiet "$commit") ||
  fail "Tag $tag changes more than the version on top of master $parent"

echo "Tag $tag: master $parent + version ${tag#v}" >&2
