#!/usr/bin/env bash
# Make golden `lake update` cases from local Git repositories.
# Usage: gen.sh TOOLCHAIN_DIR OUT_DIR [CASE...]
set -euo pipefail

TCDIR=$(cd "$1" && pwd)
OUT=$(mkdir -p "$2" && cd "$2" && pwd)
shift 2
GEN=$(cd "$(dirname "$0")" && pwd)
LAKE=$TCDIR/bin/lake
VER=$("$TCDIR/bin/lean" --version | sed -E 's/^Lean \(version ([^,]+),.*/\1/')
TC="leanprover/lean4:v$VER"
BASE=$HOME/zan-resolver/g/v$VER

export PATH=$TCDIR/bin:/usr/local/bin:/usr/bin:/bin
export HOME=$BASE/home
export GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1
export GIT_AUTHOR_NAME=zan GIT_AUTHOR_EMAIL=zan@example.invalid
export GIT_COMMITTER_NAME=zan GIT_COMMITTER_EMAIL=zan@example.invalid
unset ELAN ELAN_HOME ELAN_TOOLCHAIN LAKE_PKG_URL_MAP LEAN_PATH LEAN_SYSROOT LAKE_HOME
mkdir -p "$HOME"
TICK=0

# pkg DIR NAME [BRANCH]: a new package with a Git repository.
pkg() {
  mkdir -p "$W/$1"
  git -C "$W/$1" init -q -b "${3:-master}"
  printf 'name = "%s"\n' "$2" >"$W/$1/lakefile.toml"
  printf '%s\n' "$TC" >"$W/$1/lean-toolchain"
  printf '.lake\n' >"$W/$1/.gitignore"
}

# plain DIR NAME: a new package with no Git repository.
plain() {
  mkdir -p "$W/$1"
  printf 'name = "%s"\n' "$2" >"$W/$1/lakefile.toml"
  printf '%s\n' "$TC" >"$W/$1/lean-toolchain"
}

# req DIR NAME KEY=VALUE...: add a require to DIR's lakefile.toml.
req() {
  local dir=$1 name=$2
  shift 2
  {
    printf '\n[[require]]\nname = "%s"\n' "$name"
    for kv in "$@"; do
      case $kv in
      copy=*) printf '%s = %s\n' "${kv%%=*}" "${kv#*=}" ;;
      *) printf '%s = "%s"\n' "${kv%%=*}" "${kv#*=}" ;;
      esac
    done
  } >>"$W/$dir/lakefile.toml"
}

url() { printf 'file://%s/%s' "$W" "$1"; }

# commit DIR MSG: commit all changes at a fixed date.
commit() {
  TICK=$((TICK + 1))
  local d="@$((1767225600 + TICK)) +0000"
  git -C "$W/$1" add -A
  GIT_AUTHOR_DATE=$d GIT_COMMITTER_DATE=$d git -C "$W/$1" commit -q --allow-empty -m "$2"
}

# bump DIR MSG: change a file and commit.
bump() {
  printf '%s\n' "$2" >>"$W/$1/NOTES"
  commit "$1" "$2"
}

tag() { git -C "$W/$1" tag "$2" "${3:-HEAD}"; }
atag() {
  TICK=$((TICK + 1))
  GIT_COMMITTER_DATE="@$((1767225600 + TICK)) +0000" git -C "$W/$1" tag -a -m "$2" "$2"
}

# update DIR ARGS...: run `lake update` in a package, quietly.
update() {
  local dir=$1
  shift
  (cd "$W/$dir" && "$LAKE" update "$@") >"$W/.log-$dir" 2>&1 || {
    echo "lake update failed in $dir" >&2
    cat "$W/.log-$dir" >&2
    return 1
  }
}

# record NAME ARGS...: run the measured `lake update` in root.
record() {
  local name=$1
  shift
  python3 -I "$GEN/run.py" "$LAKE" "$VER" "$W" "$OUT/$name.json" "${RUN_OPTS[@]}" -- "$@"
}

start() {
  W=$BASE/$1
  rm -rf "$W"
  mkdir -p "$W"
  RUN_OPTS=()
}

# Root requires a and b; both pin c at different tags.
case_diamond() {
  start diamond
  pkg c c; commit c c1; tag c v1; bump c c2; tag c v2; bump c c3
  pkg a a; req a c git="$(url c)" rev=v1; update a; commit a a1
  pkg b b; req b c git="$(url c)" rev=v2; update b; commit b b1
  plain root root; req root a git="$(url a)"; req root b git="$(url b)"
  record diamond
  # The same, with the requires in the other order.
  plain root2 root
  rm -rf "$W/root"; mv "$W/root2" "$W/root"
  req root b git="$(url b)"; req root a git="$(url a)"
  record diamond-swapped
}

# a pins c at an old commit; c moved since.
case_inherited() {
  start inherited
  pkg c c; commit c c1
  pkg a a; req a c git="$(url c)"; update a; commit a a1
  bump c c2
  plain root root; req root a git="$(url a)"
  record inherited
  # Naming an inherited package changes nothing.
  record inherited-update-c c
}

# The root requires c too, so its own pin wins.
case_override() {
  start override
  pkg c c; commit c c1; tag c v1; bump c c2
  pkg a a; req a c git="$(url c)" rev=v1; update a; commit a a1
  plain root root; req root a git="$(url a)"; req root c git="$(url c)" rev=master
  record override
  # With --keep-toolchain, and the root's own require first.
  plain root2 root; rm -rf "$W/root"; mv "$W/root2" "$W/root"
  req root c git="$(url c)" rev=master; req root a git="$(url a)"
  record override-keep --keep-toolchain
  rm -rf "$W/root/.lake" "$W/root/lake-manifest.json"
  record override-first
}

# Path dependencies, in the root and inside a Git dependency.
case_path() {
  start path
  pkg a a
  mkdir -p "$W/a/sub"; printf 'name = "asub"\n' >"$W/a/sub/lakefile.toml"
  req a asub path=sub; update a; commit a a1
  # b has a path dependency but no manifest.
  pkg b b
  mkdir -p "$W/b/sub"; printf 'name = "bsub"\n' >"$W/b/sub/lakefile.toml"
  req b bsub path=sub; commit b b1
  plain root root
  plain root/deps/p p
  plain root/deps/q q
  plain root/shared shared
  req root/deps/p shared path=../../shared
  req root p path=deps/p; req root q path=./deps/q
  req root a git="$(url a)"; req root b git="$(url b)"
  record path
}

# A require name that is not the package's own name, and names that need
# escaping.
case_rename() {
  start rename
  pkg bar bar; commit bar bar1
  pkg dash my-pkg; commit dash dash1
  plain root root
  req root foo git="$(url bar)"; req root my-pkg git="$(url dash)"
  record rename
}

# A tag and a branch with the same name, at different commits.
case_tagbranch() {
  start tagbranch
  pkg c c; commit c c1; tag c v1; bump c c2; git -C "$W/c" branch v1; bump c c3
  plain root root; req root c git="$(url c)" rev=v1
  record tagbranch
}

# Annotated tags and a full commit hash.
case_annotated() {
  start annotated
  pkg c c; commit c c1; atag c v1; bump c c2
  pkg d d; commit d d1; local sha; sha=$(git -C "$W/d" rev-parse HEAD); bump d d2
  plain root root; req root c git="$(url c)" rev=v1; req root d git="$(url d)" rev="$sha"
  record annotated
}

# No rev, and the default branch is not master.
case_defaultbranch() {
  start defaultbranch
  pkg m m main; commit m m1
  pkg n n main; commit n n1; git -C "$W/n" branch master; bump n n2
  plain root root; req root n git="$(url n)"
  record defaultbranch-both
  req root m git="$(url m)"
  record defaultbranch-main-only
}

# `lake update a` keeps the other root packages where they are.
case_selective() {
  start selective
  pkg c c; commit c c1
  pkg d d; commit d d1
  pkg a a; req a d git="$(url d)"; update a; commit a a1
  plain root root; req root a git="$(url a)"; req root c git="$(url c)"
  (cd "$W/root" && "$LAKE" update) >/dev/null 2>&1
  bump c c2; bump d d2
  (cd "$W/a" && "$LAKE" update) >/dev/null 2>&1; commit a a2
  record selective-a a
  record selective-unknown nosuch
  record selective-full
}

# A dependency in a subdirectory of its repository.
case_subdir() {
  start subdir
  pkg m mono
  mkdir -p "$W/m/pkgs/x"; printf 'name = "x"\n' >"$W/m/pkgs/x/lakefile.toml"
  printf '%s\n' "$TC" >"$W/m/pkgs/x/lean-toolchain"
  commit m m1
  plain root root; req root x git="$(url m)" subDir=pkgs/x
  record subdir
}

# Dependencies with other toolchains.
case_toolchain() {
  start toolchain
  pkg a a; printf 'leanprover/lean4:v4.99.0\n' >"$W/a/lean-toolchain"; commit a a1
  pkg b b; printf 'leanprover/lean4:nightly-2026-01-01\n' >"$W/b/lean-toolchain"; commit b b1
  pkg c c; printf 'leanprover/lean4:v4.1.0\n' >"$W/c/lean-toolchain"; commit c c1
  plain root root; req root a git="$(url a)"; req root b git="$(url b)"
  record toolchain-clash
  plain root2 root; rm -rf "$W/root"; mv "$W/root2" "$W/root"
  req root c git="$(url c)"
  record toolchain-older
  req root a git="$(url a)"
  record toolchain-newer
}

# A dependency whose manifest fixes the toolchain.
case_fixed() {
  start fixed
  pkg a a; printf 'fixedToolchain = true\n' >>"$W/a/lakefile.toml"
  printf 'leanprover/lean4:v4.1.0\n' >"$W/a/lean-toolchain"
  update a; commit a a1
  plain root root; req root a git="$(url a)"
  record fixed-older
}

# The same name required twice by the root.
case_duplicate() {
  start duplicate
  pkg c c; commit c c1; tag c v1; bump c c2
  plain root root; req root c git="$(url c)" rev=v1; req root c git="$(url c)"
  record duplicate
  rm -rf "$W/root/.lake" "$W/root/lake-manifest.json"
  record duplicate-keep --keep-toolchain
}

# LAKE_PKG_URL_MAP moves one package to another URL.
case_urlmap() {
  start urlmap
  pkg c c; commit c c1
  pkg mirror c; commit mirror m1
  plain root root; req root c git="$(url c)"
  RUN_OPTS=(--env "LAKE_PKG_URL_MAP={\"c\": \"$(url mirror)\"}")
  record urlmap
}

# A previous manifest that does not load.
case_badmanifest() {
  start badmanifest
  pkg c c; commit c c1
  plain root root; req root c git="$(url c)"
  printf '{"version": "9.9.9", "packages": []}\n' >"$W/root/lake-manifest.json"
  record badmanifest
  printf '{"version": "9.9.9", "packages": []}\n' >"$W/root/lake-manifest.json"
  record badmanifest-named c
}

# Packages from a local Reservoir.
case_reservoir() {
  start reservoir
  pkg c c; commit c c1; tag c v1; bump c c2; tag c v2
  git -C "$W/c" branch -q dev; bump c c3
  local s1 s2
  s1=$(git -C "$W/c" rev-parse v1); s2=$(git -C "$W/c" rev-parse v2)
  cat >"$W/reservoir.json" <<EOF
{
  "o/c": {"data": {"name": "c", "fullName": "o/c", "sources": [
    {"type": "git", "host": "github", "repoUrl": "https://github.com/o/c",
     "gitUrl": "$(url c)", "defaultBranch": "dev"}]}},
  "o/c/versions": {"data": [
    {"version": "2.0.0", "revision": "$s2", "tag": "v2"},
    {"version": "1.0.0", "revision": "$s1", "tag": "v1"}]},
  "o/d": {"data": {"name": "d", "fullName": "o/d", "sources": [
    {"type": "git", "host": "github", "repoUrl": "https://github.com/o/c",
     "gitUrl": "$(url c)", "defaultBranch": "dev"}]}},
  "o/d/versions": {"data": [
    {"version": "2.0.0", "revision": "$s2", "tag": "v2"},
    {"version": "1.0.0", "revision": "$s1", "tag": "v1"}]},
  "o/e": {"data": {"name": "e-dir", "fullName": "o/e", "sources": [
    {"type": "git", "host": "github", "repoUrl": "https://github.com/o/c",
     "gitUrl": "$(url c)", "defaultBranch": "dev"}]}}
}
EOF
  RUN_OPTS=(--reservoir "$W/reservoir.json")
  plain root root
  req root c scope=o; req root d scope=o version="^1.0"; req root e scope=o rev=v1
  record reservoir
  plain root2 root; rm -rf "$W/root"; mv "$W/root2" "$W/root"
  req root c scope=o version=">=3.0.0"
  record reservoir-no-version
  plain root2 root; rm -rf "$W/root"; mv "$W/root2" "$W/root"
  req root zz scope=o
  record reservoir-not-indexed
}

# A copied path dependency (manifest 1.3.0 and later).
case_copy() {
  start copy
  pkg a a
  mkdir -p "$W/a/sub"; printf 'name = "asub"\n' >"$W/a/sub/lakefile.toml"
  req a asub path=sub copy=true; update a; commit a a1
  plain root root
  plain root/deps/p p
  req root p path=deps/p copy=true; req root a git="$(url a)"
  record copy
}

# A copied path dependency of the root only.
case_copyroot() {
  start copyroot
  pkg a a; commit a a1
  plain root root
  plain root/deps/p p
  req root p path=deps/p copy=true; req root a git="$(url a)"
  record copyroot
}

# A custom packages directory.
case_packagesdir() {
  start packagesdir
  pkg c c; commit c c1
  pkg a a; req a c git="$(url c)"; update a; commit a a1
  plain root root
  printf 'packagesDir = "vendor"\n' >>"$W/root/lakefile.toml"
  req root a git="$(url a)"
  record packagesdir
}

# Deeper graph: breadth-first order and reverse order of requires.
case_order() {
  start order
  for n in x y z w; do pkg "$n" "$n"; commit "$n" "${n}1"; done
  pkg b b; req b x git="$(url x)"; req b y git="$(url y)"; update b; commit b b1
  pkg a a; req a w git="$(url w)"; update a; commit a a1
  pkg c c; req c z git="$(url z)"; update c; commit c c1
  plain root root
  req root a git="$(url a)"; req root b git="$(url b)"; req root c git="$(url c)"
  record order
}

CASES=(diamond inherited override path rename tagbranch annotated defaultbranch
  selective subdir toolchain fixed duplicate urlmap badmanifest reservoir copy copyroot packagesdir order)
if [ $# -gt 0 ]; then CASES=("$@"); fi
for c in "${CASES[@]}"; do
  echo "== $c"
  "case_$c"
done
