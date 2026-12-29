#!/usr/bin/env bash
# Give this build of zan the number of the newest release, if its own number
# has no release yet.
#
# `zan pack` puts the zan release with its own version into the bundle. While
# a release is in work, the new version has no release, and the check of the
# new code would stop there. Only the number changes, not the code.
#
# It needs `gh` with GH_TOKEN, and changes Cargo.toml and Cargo.lock.
set -euo pipefail

own=$(sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml | head -n 1)
newest=$(gh release view --repo "${GITHUB_REPOSITORY}" --json tagName --jq .tagName)
newest=${newest#v}
[ -n "${own}" ] && [ -n "${newest}" ]
if [ "${own}" = "${newest}" ] ||
  gh release view "v${own}" --repo "${GITHUB_REPOSITORY}" --json tagName > /dev/null 2>&1; then
  echo "zan ${own} has a release"
  exit 0
fi
OWN="${own}" NEWEST="${newest}" perl -pi -e \
  's/"\Q$ENV{OWN}\E"/"$ENV{NEWEST}"/ if /^version = / || /path = "crates\//' Cargo.toml
cargo update --quiet --workspace
echo "zan ${own} has no release yet: this check builds it as ${newest}"
