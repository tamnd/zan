#!/usr/bin/env bash
# What Lake does with the packages before it builds, and what `zan plan`
# says. `lake build --no-build` checks out the commits as `lake build` does
# and compiles nothing. If it changes a package, zan must not give a plan of
# the old files: its exit code is 1 (Z0320), with and without the trace
# index. If it changes nothing, zan must give a plan that says if Lake
# builds. The packages are small and local, so nothing comes from the
# network after the toolchain.
#
# usage: plan-packages.sh EMPTY-DIRECTORY LEAN-TAG
# `zan` and the `lake` proxy of zan must be on the PATH.
set -euo pipefail
root=$(cd "$1" && pwd -P) tag=$2
export GIT_CONFIG_GLOBAL=$root/gitconfig GIT_CONFIG_NOSYSTEM=1
git config --global user.name zan
git config --global user.email zan@example.invalid
git config --global init.defaultBranch main
git config --global advice.detachedHead false
git config --global protocol.file.allow always
status=0
fail() { echo "::error::$1"; status=1; }

# The package dep, with the commits r1 (tag v1) and r2 (tag v2).
mkdir "$root/dep"
cd "$root/dep"
git init -q
printf 'name = "dep"\n\n[[lean_lib]]\nname = "Dep"\n' > lakefile.toml
printf '.lake\n' > .gitignore
echo "leanprover/lean4:$tag" > lean-toolchain
echo 'def dep := 1' > Dep.lean
git add -A
git commit -q -m one
git tag v1
echo 'def dep := 2' > Dep.lean
git commit -q -a -m two
git tag v2
r1=$(git rev-parse v1) r2=$(git rev-parse v2)

# The path package loc, and the project.
mkdir "$root/loc" "$root/demo"
cd "$root/loc"
printf 'name = "loc"\n\n[[lean_lib]]\nname = "Loc"\n' > lakefile.toml
echo 'def loc := 1' > Loc.lean
cd "$root/demo"
cat > lakefile.toml <<TOML
name = "demo"
defaultTargets = ["Demo"]

[[require]]
name = "dep"
git = "file://$root/dep"
rev = "v1"

[[require]]
name = "loc"
path = "../loc"

[[lean_lib]]
name = "Demo"
TOML
echo "leanprover/lean4:$tag" > lean-toolchain
printf 'import Dep\nimport Loc\ndef demo := dep + loc\n' > Demo.lean
lake update
lake build
clone=.lake/packages/dep
over=.lake/package-overrides.json
cp lake-manifest.json "$root/manifest.json"

# entry REV: the manifest with REV for dep.
entry() {
  jq --arg rev "$1" '(.packages[] | select(.name == "dep") | .rev) = $rev' "$root/manifest.json"
}
pin() { entry "$1" > lake-manifest.json; }
# back: dep is a new clone at r1 with the build files of r1.
lake build > /dev/null 2>&1
cp -a "$clone" "$root/clone"
back() {
  rm -rf "$clone" "$over"
  cp -a "$root/clone" "$clone"
  cp "$root/manifest.json" lake-manifest.json
}
head_of() { git -C "$clone" rev-parse HEAD 2> /dev/null || echo none; }

# zan_plan CASE CODE: `zan plan` exits with CODE, with and without the
# index, and both plans are the same. The plan is in $root/plan.json.
zan_plan() {
  local got index
  for index in 0 1; do
    got=0
    ZAN_TRACE_INDEX=$index zan --json plan > "$root/out-$index.json" || got=$?
    [ "$got" = "$2" ] || fail "$1: zan plan exited with $got, not $2: $(cat "$root/out-$index.json")"
    jq -c 'select(.type == "result") | .data // empty' "$root/out-$index.json" > "$root/plan-$index.json"
  done
  cmp -s "$root/plan-0.json" "$root/plan-1.json" || fail "$1: another plan with the index"
  mv "$root/plan-0.json" "$root/plan.json"
}
# lake_now: the exit code of the real Lake is $lake.
lake_now() {
  lake=0
  lake build --no-build > "$root/lake.log" 2>&1 || lake=$?
}
# known CASE: Lake changes no package, and zan says if Lake builds.
known() {
  local before builds
  before=$(head_of)
  zan_plan "$1" 0
  lake_now
  [ "$(head_of)" = "$before" ] || fail "$1: Lake moved the clone from $before to $(head_of)"
  builds=$(jq '(.builds + .may_build + .unknown) | length' "$root/plan.json")
  echo "$1: Lake exits with $lake and keeps ${before:0:7}, and zan has $builds modules to build"
  case $lake,$builds in
    0,0 | 3,[1-9]*) ;;
    *) fail "$1: Lake exits with $lake, but zan has $builds modules to build: $(cat "$root/lake.log")" ;;
  esac
}
# unknown CASE HEAD: zan cannot tell for Dep, and Lake leaves the clone at
# HEAD (`any` if this depends on the remote).
unknown() {
  local before
  before=$(head_of)
  zan_plan "$1" 1
  [ "$(jq -r '.unknown[] | select(.module == "Dep") | .kind' "$root/plan.json")" = checkout ] \
    || fail "$1: Dep is not unknown: $(cat "$root/plan.json")"
  [ "$(jq '.up_to_date | index("Demo")' "$root/plan.json")" = null ] || fail "$1: zan says that Demo is up to date"
  jq -r '.unknown[0].reason' "$root/plan.json"
  zan plan 2>&1 > /dev/null | sed -n 's/^ *\(hint\|help\)/  \1/p' || true
  lake_now
  echo "$1: Lake exits with $lake, ${before:0:7} -> $(head_of | cut -c1-7)"
  [ "$2" = any ] || [ "$(head_of)" = "$2" ] || fail "$1: Lake left the clone at $(head_of), not $2: $(cat "$root/lake.log")"
}

known "the commit of the manifest"
echo 'def dep := 3' > "$clone/Dep.lean"
known "a changed file at the right commit"
[ "$lake" = 3 ] || fail "Lake does not build the changed file"
back
echo 'def loc := 2' > ../loc/Loc.lean
known "a changed path dependency"
echo 'def loc := 1' > ../loc/Loc.lean

pin "$r2"
unknown "another commit" "$r2"
back
pin "$r2"
zan sync
[ "$(head_of)" = "$r2" ] || fail "zan sync did not move the clone"
known "another commit, after zan sync"
back
pin "$r2"
echo 'def dep := 3' > "$clone/Dep.lean"
unknown "another commit and a changed file" any
back
git -C "$clone" commit -q --allow-empty -m local
unknown "a local commit" "$r1"
back

pin v2
unknown "a tag" any
back
pin v1
unknown "the tag of the commit at HEAD" any
back
pin "${r2:0:7}"
unknown "a short hash" any
back

entry "$r2" > "$over"
unknown "the overrides have another commit" "$r2"
back
entry "$r1" | jq '.packages |= map(select(.name == "dep") | .name = "more")' > "$over"
known "the overrides have a package that the manifest does not have"
cp -a "$clone" "$root/local"
echo 'def dep := 4' > "$root/local/Dep.lean"
jq '.packages |= map(select(.name == "dep")
  | {type: "path", name, scope, inherited, configFile, manifestFile, dir: "../local"})' \
  "$root/manifest.json" > "$over"
known "the overrides have a directory"
[ "$lake" = 3 ] || fail "Lake does not build the files of the directory"
echo '{' > "$over"
zan_plan "damaged overrides" 1
lake_now
[ "$lake" != 0 ] || fail "Lake reads damaged overrides"
back

# Other kinds of clones. Each has the build files of r1.
for kind in shallow alternates worktree; do
  rm -rf "$clone"
  case $kind in
    shallow) git clone -q --depth 1 --branch v1 "file://$root/dep" "$clone" ;;
    alternates) git clone -q --shared "$root/dep" "$clone" && git -C "$clone" remote set-url origin "file://$root/dep" ;;
    worktree)
      rm -rf "$root/base"
      git clone -q "file://$root/dep" "$root/base"
      git -C "$root/base" worktree add -q --detach "$PWD/$clone" "$r1"
      ;;
  esac
  git -C "$clone" checkout -q --detach "$r1"
  cp -a "$root/clone/.lake" "$clone/"
  known "$kind clone"
  pin "$r2"
  unknown "$kind clone at another commit" "$r2"
  back
done

rm lake-manifest.json
zan_plan "no manifest" 1
grep -q Z0320 "$root/out-0.json" || fail "no manifest: $(cat "$root/out-0.json")"
[ ! -s "$root/plan.json" ] || fail "no manifest: zan gives a plan"
lake_now
[ -f lake-manifest.json ] || fail "no manifest: Lake did not write one"
rm lake-manifest.json
zan sync
known "no manifest, after zan sync"
back
jq '.packages = []' "$root/manifest.json" > lake-manifest.json
zan_plan "a manifest with no package" 1
lake_now
[ "$lake" != 0 ] || fail "Lake builds with a manifest that has no package"
exit "$status"
