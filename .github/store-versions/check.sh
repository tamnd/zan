#!/usr/bin/env bash
# check.sh OLD NEW WORK: one store for two versions of zan.
#
# OLD and NEW are two zan programs. The script makes a store with the one,
# uses it with the other, and then uses it with the first one again. No step
# cleans the store. With --offline, zan stops if the store does not have what
# it needs, so these steps prove that a version can read the data of another.
set -euo pipefail

old=$(realpath "$1")
new=$(realpath "$2")
mkdir -p "$3"
work=$(realpath "$3")
lean=v4.37.1

# The settings and the list of projects of the test are not those of the user.
export ZAN_CONFIG_DIR="$work/config" ZAN_HOME="$work/home"

step() {
  printf '\n== %s\n' "$*"
}

project() {
  mkdir -p "$1"
  printf 'leanprover/lean4:%s\n' "$lean" >"$1/lean-toolchain"
  cat >"$1/lakefile.toml" <<TOML
name = "demo"
defaultTargets = ["Demo"]

[[require]]
name = "mathlib"
git = "https://github.com/leanprover-community/mathlib4"
rev = "$lean"

[[lean_lib]]
name = "Demo"
TOML
  printf 'import Mathlib.Order.Basic\n\ntheorem two (p : Prop) (h : p) : p ∧ p := ⟨h, h⟩\n' >"$1/Demo.lean"
}

# use PROGRAM DIR [OPTION]: make a project in DIR, sync and build it.
use() {
  local zan=$1 dir=$2
  shift 2
  project "$dir"
  if [ -f "$work/lake-manifest.json" ]; then
    cp "$work/lake-manifest.json" "$dir/"
  fi
  (cd "$dir" && "$zan" "$@" sync && "$zan" "$@" build)
  cp "$dir/lake-manifest.json" "$work/"
  # A project has 6 GB of build files, and the next step makes its own.
  if [ "${keep:-}" != 1 ]; then
    rm -rf "$dir"
  fi
}

"$old" --version
"$new" --version

step "a store of the old zan"
export ZAN_CACHE_DIR="$work/store-1"
keep=1 use "$old" "$work/a"
step "the new zan in the project of the old zan"
(cd "$work/a" && "$new" --offline sync && "$new" --offline build)
step "the old zan in the same project again"
(cd "$work/a" && "$old" --offline sync && "$old" --offline build)
rm -rf "$work/a"
step "the new zan makes a project from the store of the old zan"
use "$new" "$work/b" --offline
step "the new zan checks each file of the store"
"$new" cache verify
step "the old zan still makes a project"
use "$old" "$work/c" --offline

step "a store of the new zan"
rm -rf "$ZAN_CACHE_DIR"
export ZAN_CACHE_DIR="$work/store-2"
use "$new" "$work/d"
step "the old zan makes a project with the store of the new zan"
use "$old" "$work/e"
step "the new zan still makes a project"
use "$new" "$work/f" --offline
step "the new zan checks each file of the store"
"$new" cache verify

step "no fault"
