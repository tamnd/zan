#!/bin/bash
# The scripts in single quotes get their values as arguments.
# shellcheck disable=SC2016
# Usage: check.sh LAKE WORK [root | root-in-user-project]
#
# Check that Lake leaves alone the build files that a project links from
# a tree, in the layout of `zan cache get --link-mode hardlink`. The
# script builds a small project p0, copies its build files into a tree
# with mode 0444, and links the tree into a second project p1: the
# `.trace` and `.hash` files are copies (0644), the other build files are
# hard links. Then it runs Lake in p1 in ten ways. After each run, the
# tree must have the same bytes, inodes, modes and times, and Lake must
# exit with 0.
#
# LAKE is the `lake` program: the `lake` of a toolchain, or the `lake`
# proxy of zan. For the proxy, p1 also gets the record of zan, so that the
# proxy knows that p1 links a tree.
#
# With no third argument, the user of the script makes the tree and runs
# Lake. With `root`, root does both. With `root-in-user-project`, the user
# makes the tree and root runs Lake.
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
as_maker() { "${SUDO[@]}" env "${VARS[@]}" "$@"; }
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
    find "$W/tree" -type f -exec chmod 0444 {} +
    mkdir -p "$W/p1"
    cp -a "$W/p0/lakefile.lean" "$W/p0/Foo" "$W/p0/Foo.lean" "$W/p1/"
    for f in lean-toolchain lake-manifest.json; do
      if [ -e "$W/p0/$f" ]; then cp -a "$W/p0/$f" "$W/p1/"; fi
    done
    cd "$W/tree"
    find . -type d -exec mkdir -p "$W/p1/.lake/build/{}" \;
    find . -type f | while read -r f; do
      case "$f" in
        *.olean | *.olean.server | *.olean.private | *.ilean | *.ir | *.ir.sig | *.c | *.bc | *.ltar)
          ln "$f" "$W/p1/.lake/build/$f" ;;
        *) cp -p "$f" "$W/p1/.lake/build/$f"; chmod 0644 "$W/p1/.lake/build/$f" ;;
      esac
    done
    if [ -n "$RECORD" ]; then
      mkdir -p "$W/p1/.lake/zan"
      printf "%064d\n" 0 | tr 0 a > "$W/p1/.lake/zan/mathlib-tree-v1"
    fi' sh "$W" "${RECORD:-}"
}

# The bytes, inode, mode and time of each file of the tree.
state() {
  (cd "$W/tree" && find . -type f | sort | while read -r f; do
    printf '%s %s %s\n' "$(sha256sum < "$f" | cut -c1-16)" "$(stat -c '%i %a %Y' "$f")" "$f"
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
  after=$(state)
  if [ "$rc" -eq 0 ] && [ "$before" = "$after" ]; then
    echo "ok    $name"
    return
  fi
  FAILED=1
  echo "FAIL  $name"
  if [ "$rc" -ne 0 ]; then
    echo "  Lake exited with $rc:"
    tail -20 "$W/$name.log" | sed 's/^/    /'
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
