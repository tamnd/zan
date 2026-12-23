#!/bin/bash
# Temporary: the prototype of `--link-mode clone` against the unpack, on
# one file system. Not for main.
# Arguments: fs workdir zan clonebench keep-store lake-versions...
#
# U: `zan cache get` (unpack, no tree).
# A: `--link-mode clone`, the first project unpacks and clones each module
#    into a new tree of the store.
# Ax: an extra project clones the tree of A.
# B1: `--link-mode clone` with ZAN_CLONE_FIRST=defer: the first project
#    only unpacks and asks for a tree.
# B2: the second project unpacks into a new tree and clones it.
# ROUNDS (default 3) is the number of rounds. SECTIONS (default all) names
# the parts after the rounds: content lake kill stall proof.
set -euo pipefail
ROUNDS=${ROUNDS:-3}
SECTIONS=${SECTIONS:-content lake kill stall proof}
want() { case " $SECTIONS " in *" $1 "*) return 0 ;; *) return 1 ;; esac; }
fs=$1 M=$2 zan=$3 cb=$4 keep=$5
shift 5
versions=("$@")
LEAN=${LEAN:-v4.37.1}
here=$(cd "$(dirname "$0")" && pwd)
os=$(uname -s)
store=$M/store ref=$M/ref p=$M/p q=$M/q
export ZAN_HOME=$M/home ZAN_CACHE_DIR=$store
unset ZAN_LINK_MODE ZAN_CLONE_FIRST
trees=$store/mathlib-clone-trees-v1
used() { python3 -I -c 'import os,sys; s=os.statvfs(sys.argv[1]); print((s.f_blocks-s.f_bfree)*s.f_frsize>>10)' "$M"; }
now() { python3 -I -c 'import time; print(f"{time.time():.3f}")'; }
flush() {
  sync
  if [ "$fs" = btrfs ]; then sudo btrfs filesystem sync "$M" > /dev/null; sleep 2; sync; fi
}
# clean DIR: remove the build trees and the zan files of a project.
clean() {
  chmod -R u+w "$1"/.lake/packages/*/.lake 2>/dev/null || true
  rm -rf "$1"/.lake/packages/*/.lake/build "$1"/.lake/packages/*/.lake/build.zan-clone-* "$1/.lake/zan"
  flush
}
notree() {
  chmod -R u+w "$trees" 2>/dev/null || true
  rm -rf "$trees"
  flush
}
# The root of the tree for clones, if there is one.
treeroot() {
  local d
  for d in "$trees"/*/; do
    if [ -d "$d.lake" ]; then echo "${d%/}"; return; fi
  done
}
# timed LABEL CWD COMMAND...: one line with the time and the new disk.
timed() {
  local label=$1 cwd=$2 u0 u1
  shift 2
  u0=$(used)
  python3 -I "$here/measure.py" "$label" "$M/out.txt" "$cwd" "$@" | tee "$M/last.txt" | tr '\n' ' '
  flush
  u1=$(used)
  echo "disk=$(((u1 - u0) >> 10))MiB"
  { grep -iE 'tree|clone|unpacked|linked|error' "$M/out.txt" || true; } | head -4 | sed 's/^/    out: /'
}
CORES=()
# Make a tree with way A if there is none.
need_tree() { [ -n "$(treeroot)" ] || run "$fs make a tree" A > /dev/null; }
# indir DIR COMMAND...: run the command in DIR.
indir() { (cd "$1" && shift && exec "$@"); }
run() {
  local label=$1 m=$2
  case $m in
    U) clean "$p"; notree; timed "$label" "$p" ${CORES[@]+"${CORES[@]}"} "$zan" cache get ;;
    A) clean "$p"; notree; timed "$label" "$p" env ZAN_LINK_MODE=clone ${CORES[@]+"${CORES[@]}"} "$zan" cache get ;;
    Ax) clean "$q"; timed "$label" "$q" env ZAN_LINK_MODE=clone ${CORES[@]+"${CORES[@]}"} "$zan" cache get ;;
    B1) clean "$p"; notree; timed "$label" "$p" env ZAN_LINK_MODE=clone ZAN_CLONE_FIRST=defer ${CORES[@]+"${CORES[@]}"} "$zan" cache get ;;
    B2) clean "$q"; timed "$label" "$q" env ZAN_LINK_MODE=clone ZAN_CLONE_FIRST=defer ${CORES[@]+"${CORES[@]}"} "$zan" cache get ;;
  esac
  case $m in
    A | B2) if [ -n "$(treeroot)" ]; then echo "    tree: yes"; else echo "    tree: NO"; fi ;;
  esac
}
# same LABEL ROOT: compare the build files under ROOT with the reference.
same() {
  if [ -z "$2" ]; then echo "  $1: NO tree"; return; fi
  python3 -I "$here/digest.py" "$2" content > "$M/cmp.txt"
  if cmp -s "$M/ref.txt" "$M/cmp.txt"; then
    echo "  $1: the same $(wc -l < "$M/cmp.txt") files as the reference (bytes, sizes, modes)"
  else
    echo "  $1: DIFFERENT from the reference"
    diff "$M/ref.txt" "$M/cmp.txt" | head -10 | sed 's/^/    /' || true
  fi
}

echo "## $fs"
echo '```'
df -k "$M"
mkdir -p "$store"
cp -a "$keep"/toolchains* "$store/"
flush
timed "$fs reference project (zan new, with download)" "$M" "$zan" new "$ref" --mathlib="$LEAN"
"$zan" new "$p" --mathlib="$LEAN" > /dev/null 2>&1
"$zan" new "$q" --mathlib="$LEAN" > /dev/null 2>&1
python3 -I "$here/digest.py" "$ref" content > "$M/ref.txt"
echo "reference: $(wc -l < "$M/ref.txt") files"

echo "### rounds (alternating pairs)"
cores_list="all"
if [ "$os" = Linux ]; then cores_list="all 2"; fi
for cores in $cores_list; do
  if [ "$cores" = 2 ]; then CORES=(taskset -c 0,1); else CORES=(); fi
  for r in $(seq 1 "$ROUNDS"); do
    if [ $((r % 2)) = 1 ]; then order="U A Ax B1 B2"; else order="B1 B2 A Ax U"; fi
    for m in $order; do run "$fs cores=$cores r$r $m" "$m" | tee -a "$M/rounds.txt"; done
  done
done
CORES=()
echo "### summary of the rounds"
python3 -I "$here/rounds.py" "$M/rounds.txt"

if want content; then
echo "### content"
run "$fs check A" A
same "A, project" "$p"
same "A, tree" "$(treeroot)"
run "$fs check Ax" Ax
same "Ax, project" "$q"
run "$fs check B1" B1
same "B1, project" "$p"
run "$fs check B2" B2
same "B2, project" "$q"
same "B2, tree" "$(treeroot)"

fi
if want lake; then
echo "### lake build in a clone"
need_tree
run "$fs lake: Ax" Ax > /dev/null
lake=$(cd "$q" && "$zan" toolchain which lake 2> /dev/null) || true
[ -x "$lake" ] || lake=$({ find -L "$store" -path '*/bin/lake' -type f || true; } | sed -n 1p)
echo "lake: $lake"
tree=$(treeroot)
python3 -I "$here/digest.py" "$tree" full > "$M/tree-before.txt"
src=$q/.lake/packages/mathlib/Mathlib/Order/Basic.lean
cp -p "$src" "$M/Basic.lean.keep"
printf '\ntheorem zanCloneCheck : True := trivial\n' >> "$src"
timed "$fs lake build Mathlib.Order.Basic after an edit" "$q" "$lake" build Mathlib.Order.Basic
tail -2 "$M/out.txt"
find "$q/.lake/packages" -path '*/.lake/build/*' -type f \( -name '*.hash' -o -name '*.trace' \) -print0 | sort -z | xargs -0 shasum -a 256 > "$M/h0.txt"
timed "$fs lake build --rehash Mathlib.Order.Basic" "$q" "$lake" build --rehash Mathlib.Order.Basic
find "$q/.lake/packages" -path '*/.lake/build/*' -type f \( -name '*.hash' -o -name '*.trace' \) -print0 | sort -z | xargs -0 shasum -a 256 > "$M/h1.txt"
if cmp -s "$M/h0.txt" "$M/h1.txt"; then
  echo "  rehash: the $(wc -l < "$M/h0.txt") .hash and .trace files of the project did not change"
else
  echo "  rehash: .hash or .trace files of the project CHANGED"
  diff "$M/h0.txt" "$M/h1.txt" | head -10 | sed 's/^/    /' || true
fi
python3 -I "$here/digest.py" "$tree" full > "$M/tree-after.txt"
if cmp -s "$M/tree-before.txt" "$M/tree-after.txt"; then
  echo "  the tree has the same bytes, modes, inodes and mtimes ($(wc -l < "$M/tree-after.txt") files)"
else
  echo "  the tree CHANGED"
  diff "$M/tree-before.txt" "$M/tree-after.txt" | head -10 | sed 's/^/    /' || true
fi
cp -p "$M/Basic.lean.keep" "$src"

fi
if want kill; then
echo "### kill -9 and the next run"
set -m
# killrun LABEL DIR FRACTION BASE-SECONDS COMMAND...: start the command in
# DIR, kill its process group after FRACTION of BASE-SECONDS, run it again.
killrun() {
  local label=$1 dir=$2 frac=$3 base=$4 delay pid
  shift 4
  delay=$(python3 -I -c "print(f'{$frac * $base:.2f}')")
  (cd "$dir" && exec "$@") > "$M/kill.txt" 2>&1 &
  pid=$!
  sleep "$delay"
  if kill -9 -- "-$pid" 2> /dev/null; then
    echo "$label: killed after ${delay}s"
  else
    echo "$label: the run had ended before ${delay}s"
  fi
  wait "$pid" 2> /dev/null || true
  echo "  left: tmp=$(find "$store/tmp" -mindepth 1 -maxdepth 1 2> /dev/null | wc -l | tr -d ' ') staging=$(find "$dir/.lake/packages" -maxdepth 3 -name 'build.zan-clone-*' 2> /dev/null | wc -l | tr -d ' ')"
  timed "$label: next run" "$dir" "$@"
}
wall() { sed -n 's/.* wall=\([0-9.]*\)s.*/\1/p' "$M/last.txt"; }
run "$fs base U" U
u=$(wall)
for f in 0.4 0.6 0.8; do
  clean "$p"
  killrun "$fs kill U at $f" "$p" "$f" "$u" "$zan" cache get
  same "project" "$p"
done
run "$fs base A" A
a=$(wall)
for f in 0.1 0.4 0.8; do
  clean "$p"
  notree
  killrun "$fs kill A at $f" "$p" "$f" "$a" env ZAN_LINK_MODE=clone "$zan" cache get
  same "project" "$p"
  same "tree" "$(treeroot)"
done
run "$fs base Ax" Ax
x=$(wall)
for f in 0.2 0.5 0.8; do
  clean "$q"
  killrun "$fs kill Ax at $f" "$q" "$f" "$x" env ZAN_LINK_MODE=clone "$zan" cache get
  same "project" "$q"
done
for f in 0.3 0.7; do
  run "$fs B1 before the kill" B1 > /dev/null
  clean "$q"
  killrun "$fs kill B2 at $f" "$q" "$f" "$a" env ZAN_LINK_MODE=clone ZAN_CLONE_FIRST=defer "$zan" cache get
  same "project" "$q"
  same "tree" "$(treeroot)"
done
rm -rf "$M/n"
timed "$fs base zan new with a tree" "$M" env ZAN_LINK_MODE=clone "$zan" new "$M/n" --mathlib="$LEAN"
n=$(wall)
for f in 0.5 0.9; do
  rm -rf "$M/n"
  delay=$(python3 -I -c "print(f'{$f * $n:.2f}')")
  (cd "$M" && exec env ZAN_LINK_MODE=clone "$zan" new "$M/n" --mathlib="$LEAN") > "$M/kill.txt" 2>&1 &
  pid=$!
  sleep "$delay"
  kill -9 -- "-$pid" 2> /dev/null && echo "$fs kill zan new at $f: killed after ${delay}s" || echo "$fs kill zan new at $f: it had ended"
  wait "$pid" 2> /dev/null || true
  timed "$fs kill zan new at $f: zan cache get" "$M/n" env ZAN_LINK_MODE=clone "$zan" cache get
  if ! grep -q 'exit=0' "$M/last.txt"; then
    tail -5 "$M/out.txt"
    timed "$fs kill zan new at $f: zan update --lake-compat" "$M/n" "$zan" update --lake-compat
    timed "$fs kill zan new at $f: zan cache get" "$M/n" env ZAN_LINK_MODE=clone "$zan" cache get
  fi
  same "project" "$M/n"
done
set +m

fi
if want stall; then
echo "### stall of other work during a clone"
need_tree
other=$M/other
tree=$(treeroot)
python3 -I "$here/stall.py" run "$M/stall.txt" 8 "$other" "$tree"
python3 -I "$here/stall.py" sum "$M/stall.txt" 0 0 "alone"
stall() {
  local label=$1 secs=$2 t0 t1 pid
  shift 2
  python3 -I "$here/stall.py" run "$M/stall.txt" "$secs" "$other" "$tree" &
  pid=$!
  sleep 3
  t0=$(now)
  "$@" > "$M/stall-out.txt" 2>&1 || echo "  $label failed: $(tail -2 "$M/stall-out.txt")"
  t1=$(now)
  wait "$pid"
  echo "  $label took $(python3 -I -c "print(f'{$t1 - $t0:.2f}')")s"
  python3 -I "$here/stall.py" sum "$M/stall.txt" "$t0" "$t1" "$label"
}
if [ "$os" = Darwin ]; then
  rm -rf "$M/st"
  stall "one clonefile of the mathlib build tree" 20 "$cb" clonetree 1 "$tree/.lake/packages/mathlib/.lake/build" "$M/st"
  rm -rf "$M/st"
  mkdir -p "$M/st"
  stall "clonefile of each file, 8 threads" 25 "$cb" clonefile 8 "$tree" "$M/st"
  rm -rf "$M/st"
fi
clean "$q"
stall "zan cache get --link-mode clone in an extra project" 25 indir "$q" env ZAN_LINK_MODE=clone "$zan" cache get

fi
if want proof; then
echo "### hash proof on $fs"
for v in "${versions[@]}"; do
  l=$(cd "$M" && "$zan" --toolchain "leanprover/lean4:v$v" toolchain which lake 2> /dev/null) || true
  if [ ! -x "$l" ]; then echo "no lake for $v"; continue; fi
  for who in user root root-in-user-project; do
    PATH="$(dirname "$l"):$PATH" bash "$here/hashproof.sh" "$l" "$M/hp-$v-$who" "$who" || echo "hash proof: FAILED for $v as $who"
  done
done
fi
df -k "$M"
echo '```'
