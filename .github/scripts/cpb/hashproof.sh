#!/bin/bash
# The scripts in single quotes get their values as arguments.
# shellcheck disable=SC2016
# Temporary: .github/link-lake/check.sh for clones. Not for main.
# Usage: hashproof.sh LAKE WORK [root | root-in-user-project]
#
# As check.sh, but the tree is not sealed, and each build file of p1 is a
# clone of the tree (cp --reflink=always on Linux, cp -c on macOS),
# also the `.trace` and `.hash` files. After each run of Lake, a
# `lake build --rehash` in p1 must leave the `.hash` and `.trace` files of
# p1 as they are: then Lake kept them right. The tree must keep its bytes,
# inodes, modes and times.
set -uo pipefail
LAKE=$1 W=$2 WHO=${3:-user}
SUDO=()
case "$WHO" in
  user) ;;
  root) SUDO=(sudo) ;;
  root-in-user-project) ;;
  *) echo "unknown user: $WHO"; exit 2 ;;
esac
export HOME=$W/home LAKE_CACHE_DIR=$W/lake-cache
unset LAKE_ARTIFACT_CACHE
# The variables that a run as root needs.
VARS=(PATH="$PATH" HOME="$HOME" LAKE_CACHE_DIR="$LAKE_CACHE_DIR")
for name in ZAN_HOME ZAN_CACHE_DIR ZAN_CONFIG_DIR ELAN_HOME; do
  [ -n "${!name:-}" ] && VARS+=("$name=${!name}")
done
# `as_maker` makes the tree and the projects, `as_builder` runs Lake.
as_maker() { ${SUDO[@]+"${SUDO[@]}"} env "${VARS[@]}" "$@"; }
as_builder() {
  if [ "$WHO" = user ]; then env "${VARS[@]}" "$@"; else sudo env "${VARS[@]}" "$@"; fi
}
TARGETS=(Foo Foo.A:c Foo.B:c Foo.C:c)
FAILED=0

# The user owns WORK, and writes the logs there.
mkdir -p "$W" || exit 1
as_maker rm -rf "$W/p0" "$W/p1" "$W/tree" "$W/lake-cache"
as_maker mkdir -p "$W/home" "$W/p0/Foo"
as_maker bash -c '
  cd "$1"
  printf "import Lake\nopen Lake DSL\npackage foo\n@[default_target] lean_lib Foo\n" > lakefile.lean
  echo "def a : Nat := 1" > Foo/A.lean
  printf "import Foo.A\ndef b : Nat := a + 1\n" > Foo/B.lean
  printf "import Foo.B\ndef c : Nat := b + 1\n" > Foo/C.lean
  printf "import Foo.C\n" > Foo.lean
  if [ -n "$2" ]; then echo "$2" > lean-toolchain; fi' sh "$W/p0" "${TOOLCHAIN:-}"
if ! (cd "$W/p0" && as_maker "$LAKE" build "${TARGETS[@]}") > "$W/p0.log" 2>&1; then
  echo "The build of p0 failed:"; cat "$W/p0.log"; exit 1
fi
echo "$(cd "$W/p0" && as_maker "$LAKE" --version 2>&1 | head -1), as $WHO"

# Make the tree from the build files of p0, and link it into a new p1.
link() {
  as_maker bash -c '
    W=$1 RECORD=$2
    rm -rf "$W/tree" "$W/p1"
    cp -a "$W/p0/.lake/build" "$W/tree"
    mkdir -p "$W/p1"
    cp -a "$W/p0/lakefile.lean" "$W/p0/Foo" "$W/p0/Foo.lean" "$W/p1/"
    for f in lean-toolchain lake-manifest.json; do
      if [ -e "$W/p0/$f" ]; then cp -a "$W/p0/$f" "$W/p1/"; fi
    done
    cd "$W/tree"
    find . -type d -exec mkdir -p "$W/p1/.lake/build/{}" \;
    if [ "$(uname -s)" = Darwin ]; then CLONE=(cp -c -p); else CLONE=(cp --reflink=always -p); fi
    find . -type f | while read -r f; do
      "${CLONE[@]}" "$f" "$W/p1/.lake/build/$f"
    done
    if [ -n "$RECORD" ]; then
      mkdir -p "$W/p1/.lake/zan"
      printf "%064d\n" 0 | tr 0 a > "$W/p1/.lake/zan/mathlib-tree-v1"
    fi' sh "$W" "${RECORD:-}"
}

# The bytes, inode, mode and time of each file under $1 (the tree), or
# of the `.hash` and `.trace` files under $1 with "hash".
if [ "$(uname -s)" = Darwin ]; then STAT=(stat -f '%i %Lp %m'); else STAT=(stat -c '%i %a %Y'); fi
state() {
  local dir=${1:-$W/tree}
  if [ "${2:-}" = hash ]; then
    (cd "$dir" 2>/dev/null && find . -type f \( -name '*.hash' -o -name '*.trace' \) | sort | while read -r f; do
      printf '%s %s\n' "$(shasum -a 256 < "$f" | cut -c1-16)" "$f"
    done)
    return
  fi
  (cd "$dir" && find . -type f | sort | while read -r f; do
    printf '%s %s %s\n' "$(shasum -a 256 < "$f" | cut -c1-16)" "$("${STAT[@]}" "$f")" "$f"
  done)
}

# step NAME EDIT COMMAND...: link p1, append a theorem to the file EDIT
# (if not empty), run the command in p1 as the builder, and check.
step() {
  local name=$1 edit=$2; shift 2
  link
  if [ -n "$edit" ]; then
    as_maker bash -c 'echo "theorem zan_check : True := trivial" >> "$1"' sh "$W/p1/$edit"
  fi
  if [ -n "${DROP:-}" ]; then as_maker rm -f "$W/p1/.lake/build/$DROP"; fi
  local before after rc
  before=$(state)
  (cd "$W/p1" && as_builder "$@") > "$W/$name.log" 2>&1
  rc=$?
  local h0 h1 rrc=0 n
  h0=$(state "$W/p1/.lake/build" hash)
  n=$(echo "$h0" | grep -c . || true)
  if [ "$name" != clean ]; then
    (cd "$W/p1" && as_builder "$LAKE" build --rehash "${TARGETS[@]}") > "$W/$name.rehash.log" 2>&1
    rrc=$?
  fi
  h1=$(state "$W/p1/.lake/build" hash)
  after=$(state)
  # A file that was there and that the rehash changed or removed is wrong.
  # A new `.hash` file is not: Lake writes the ones that are missing.
  local changed added
  changed=$(join -1 2 -2 2 -a 1 -e none -o 0,1.1,2.1 <(echo "$h0" | sort -k2) <(echo "$h1" | sort -k2) | awk 'NF == 3 && $2 != $3')
  added=$(join -1 2 -2 2 -v 2 <(echo "$h0" | sort -k2) <(echo "$h1" | sort -k2) | grep -c . || true)
  if [ "$rc" -eq 0 ] && [ "$rrc" -eq 0 ] && [ "$before" = "$after" ] && [ -z "$changed" ]; then
    echo "ok    $name ($n .hash and .trace files, the rehash added $added)"
    return
  fi
  FAILED=1
  echo "FAIL  $name"
  if [ "$rc" -ne 0 ]; then
    echo "  Lake exited with $rc:"
    tail -20 "$W/$name.log" | sed 's/^/    /'
  fi
  if [ "$rrc" -ne 0 ]; then
    echo "  lake build --rehash exited with $rrc:"
    tail -20 "$W/$name.rehash.log" | sed 's/^/    /'
  fi
  if [ -n "$changed" ]; then
    echo "  lake build --rehash changed or removed .hash or .trace files of p1 (path, before, after):"
    echo "$changed" | sed 's/^/    /'
  fi
  if [ "$before" != "$after" ]; then
    echo "  The tree changed (sha256, inode, mode, mtime, path):"
    diff <(echo "$before") <(echo "$after") | sed 's/^/    /'
  fi
}

step edit-import Foo/A.lean "$LAKE" build "${TARGETS[@]}"
step edit-leaf Foo/C.lean "$LAKE" build "${TARGETS[@]}"
step rehash "" "$LAKE" build --rehash "${TARGETS[@]}"
step edit-rehash Foo/A.lean "$LAKE" build --rehash "${TARGETS[@]}"
step clean "" "$LAKE" clean
step cache-no-op "" env LAKE_ARTIFACT_CACHE=true "$LAKE" build "${TARGETS[@]}"
step cache-edit Foo/C.lean env LAKE_ARTIFACT_CACHE=true "$LAKE" build "${TARGETS[@]}"
# Fill Lake's artifact cache from p0. A module of p1 with no trace then
# comes from the cache: the restore path of Lake.
if ! (cd "$W/p0" && as_maker env LAKE_ARTIFACT_CACHE=true "$LAKE" build "${TARGETS[@]}") > "$W/fill.log" 2>&1; then
  echo "The build that fills the artifact cache failed:"; cat "$W/fill.log"; exit 1
fi
DROP=lib/lean/Foo/A.trace step cache-restore "" env LAKE_ARTIFACT_CACHE=true "$LAKE" build "${TARGETS[@]}"
DROP=lib/lean/Foo/A.trace step restore "" "$LAKE" build "${TARGETS[@]}"
step filled-cache-edit Foo/C.lean "$LAKE" build "${TARGETS[@]}"
exit "$FAILED"
