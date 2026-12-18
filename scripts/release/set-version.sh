#!/usr/bin/env bash
# Writes a release version (X.Y.Z, no leading v) into Cargo.toml, Cargo.lock
# and package.json of the build checkout (LF or CRLF, as on Windows), so the built binary, the crate and
# the npm package carry the tag's version. Uses perl, which every GitHub
# runner image has, Windows included.
set -euo pipefail

version="${1:-}"
if [[ ! "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
  echo "error: version must be X.Y.Z, got '$version'" >&2
  exit 2
fi
export VERSION="$version"

# [package] version in Cargo.toml: the first version line in the file.
perl -0pi -e 's/^version = "[^"]*"/version = "$ENV{VERSION}"/m or die "no version in Cargo.toml\n"' Cargo.toml
# This crate's own entry in Cargo.lock.
perl -0pi -e 's/(\[\[package\]\]\r?\nname = "railwayapp"\r?\nversion = )"[^"]*"/$1"$ENV{VERSION}"/ or die "no railwayapp entry in Cargo.lock\n"' Cargo.lock
perl -0pi -e 's/"version": "[^"]*"/"version": "$ENV{VERSION}"/ or die "no version in package.json\n"' package.json

grep -m1 '^version' Cargo.toml
grep -m1 '"version"' package.json
