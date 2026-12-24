#!/bin/bash
# Temporary: the second try of `--link-mode clone` against the unpack, on
# one file system. Not for main.
# Arguments: fs workdir zan
#
# U: `zan cache get` with `copy` (the unpack of today).
# P1: `--link-mode clone`, no tree: the project unpacks and notes its path.
# P2: `--link-mode clone` in a second project: zan makes the tree from the
#     clones of P1, checks them, and clones the tree.
# P3: `--link-mode clone` in a third project: zan clones the tree.
# ROUNDS (default 5), CACHES (default cold: the page cache is dropped
# before each run; warm: not), CORESET (default "2 all" on Linux) and
# SECTIONS (default all: content source lake chmod kill damage moved two
# full) select the parts. ALT (default v4.36.0) is the other Mathlib of
# the part busy.
set -euo pipefail
ROUNDS=${ROUNDS:-5}
CACHES=${CACHES:-cold}
SECTIONS=${SECTIONS-content source busy lake chmod kill damage moved two full}
want() { case " $SECTIONS " in *" $1 "*) return 0 ;; *) return 1 ;; esac; }
fs=$1 M=$2 zan=$3
LEAN=${LEAN:-v4.37.1}
here=$(cd "$(dirname "$0")" && pwd)
os=$(uname -s)
if [ "$os" = Linux ]; then CORESET=${CORESET:-2 all}; else CORESET=all; fi
store=$M/store ref=$M/ref p=$M/p q=$M/q r=$M/r
export ZAN_HOME=$M/home ZAN_CACHE_DIR=$store ZAN_CLONE_TIMES=$M/times.txt
unset ZAN_LINK_MODE
trees=$store/mathlib-clone-trees-v1
used() { python3 -I -c 'import os,sys; s=os.statvfs(sys.argv[1]); print((s.f_blocks-s.f_bfree)*s.f_frsize>>10)' "$M"; }
flush() {
  sync
  if [ "$fs" = btrfs ]; then sudo btrfs filesystem sync "$M" > /dev/null; sleep 2; sync; fi
}
COLD=0
dropcache() {
  [ "$COLD" = 1 ] || return 0
  sync
  if [ "$os" = Linux ]; then echo 3 | sudo tee /proc/sys/vm/drop_caches > /dev/null; else sudo purge; fi
}
# clean DIR: remove the build trees and the zan files of a project.
clean() {
  chmod -R u+w "$1"/.lake/packages/*/.lake 2> /dev/null || true
  rm -rf "$1"/.lake/packages/*/.lake/build "$1"/.lake/packages/*/.lake/build.zan-clone-* "$1/.lake/zan"
  flush
}
# notree: remove the trees, the source notes and the probe.
notree() {
  chmod -R u+w "$trees" 2> /dev/null || true
  rm -rf "$trees"
  flush
}
treeroot() {
  local d
  for d in "$trees"/*/; do
    if [ -d "$d.lake" ]; then echo "${d%/}"; return; fi
  done
}
sources() { find "$trees" -maxdepth 1 -name '*.source' 2> /dev/null | wc -l | tr -d ' '; }
CORES=()
# timed LABEL CWD COMMAND...: one line with the time and the new disk.
timed() {
  local label=$1 cwd=$2 u0 u1
  shift 2
  u0=$(used)
  rm -f "$ZAN_CLONE_TIMES"
  dropcache
  python3 -I "$here/measure.py" "$label" "$M/out.txt" "$cwd" "$@" | tee "$M/last.txt" | tr '\n' ' '
  flush
  u1=$(used)
  echo "disk=$(((u1 - u0) >> 10))MiB"
  if [ -f "$ZAN_CLONE_TIMES" ]; then echo "    times: $(tr '\n' ' ' < "$ZAN_CLONE_TIMES")"; fi
  { grep -iE 'tree|clone|source|unpack|linked|error|failed' "$M/out.txt" || true; } | head -4 | sed 's/^/    out: /'
}
run() {
  local label=$1 m=$2
  case $m in
    U) clean "$p"; notree; timed "$label" "$p" env ZAN_LINK_MODE=copy ${CORES[@]+"${CORES[@]}"} "$zan" cache get ;;
    P1) clean "$p"; notree; timed "$label" "$p" env ZAN_LINK_MODE=clone ${CORES[@]+"${CORES[@]}"} "$zan" cache get ;;
    P2) clean "$q"; timed "$label" "$q" env ZAN_LINK_MODE=clone ${CORES[@]+"${CORES[@]}"} "$zan" cache get ;;
    P3) clean "$r"; timed "$label" "$r" env ZAN_LINK_MODE=clone ${CORES[@]+"${CORES[@]}"} "$zan" cache get ;;
  esac
  case $m in
    P1) echo "    source notes: $(sources), tree: $([ -n "$(treeroot)" ] && echo yes || echo no)" ;;
    P2 | P3) echo "    tree: $([ -n "$(treeroot)" ] && echo yes || echo NO)" ;;
  esac
}
# same LABEL ROOT: compare the build files under ROOT with the reference.
BAD=0
same() {
  if [ -z "$2" ]; then echo "  $1: no tree"; return; fi
  python3 -I "$here/digest.py" "$2" content > "$M/cmp.txt"
  if cmp -s "$M/ref.txt" "$M/cmp.txt"; then
    echo "  $1: the same $(wc -l < "$M/cmp.txt") files as the reference (bytes, sizes, modes)"
  else
    BAD=1
    echo "  $1: DIFFERENT from the reference"
    diff "$M/ref.txt" "$M/cmp.txt" | head -10 | sed 's/^/    /' || true
  fi
}
# left DIR: the files that a stopped run can leave.
left() {
  echo "  left: store tmp=$(find "$store/tmp" -mindepth 1 -maxdepth 1 2> /dev/null | wc -l | tr -d ' ')" \
    "clone temp=$(find "$1/.lake/packages" -name '*.zan-clone*' 2> /dev/null | wc -l | tr -d ' ')" \
    "probe=$(find "$1/.lake/packages" -name 'zan-clone-probe-*' 2> /dev/null | wc -l | tr -d ' ')"
}
# need P: make P1 and P2 if there is no tree.
need_tree() {
  if [ -z "$(treeroot)" ]; then
    run "$fs make P1" P1 > /dev/null
    run "$fs make P2" P2 > /dev/null
  fi
}

echo "## $fs"
echo '```'
df -k "$M"
uname -a
mkdir -p "$store"
flush
timed "$fs reference project (zan new, with download)" "$M" "$zan" new "$ref" --mathlib="$LEAN"
for d in "$p" "$q" "$r"; do "$zan" new "$d" --mathlib="$LEAN" > /dev/null 2>&1; done
python3 -I "$here/digest.py" "$ref" content > "$M/ref.txt"
echo "reference: $(wc -l < "$M/ref.txt") files"

echo "### rounds (U next to P1 P2 P3, order alternates)"
for cache in $CACHES; do
  if [ "$cache" = cold ]; then COLD=1; else COLD=0; fi
  for cores in $CORESET; do
    if [ "$cores" = 2 ]; then CORES=(taskset -c 0,1); else CORES=(); fi
    for i in $(seq 1 "$ROUNDS"); do
      if [ $((i % 2)) = 1 ]; then order="U P1 P2 P3"; else order="P1 P2 P3 U"; fi
      for m in $order; do run "$fs cache=$cache cores=$cores r$i $m" "$m" | tee -a "$M/rounds.txt"; done
    done
  done
done
CORES=()
COLD=0
echo "### summary of the rounds"
python3 -I "$here/rounds.py" "$M/rounds.txt"

if want content; then
  echo "### content"
  run "$fs check P1" P1
  same "P1, project" "$p"
  run "$fs check P2" P2
  same "P2, project" "$q"
  same "P2, tree" "$(treeroot)"
  run "$fs check P3" P3
  same "P3, project" "$r"
  same "P3, tree" "$(treeroot)"
  same "P1, project after P2 and P3" "$p"
fi

if want source; then
  echo "### the source changes between P1 and P2"
  run "$fs source P1" P1 > /dev/null
  b=$p/.lake/packages/mathlib/.lake/build/lib/lean/Mathlib
  # One olean gets longer, one gets one changed byte, one trace is gone.
  printf 'x' >> "$b/Order/Basic.olean"
  printf 'Z' | dd of="$b/Logic/Basic.olean" bs=1 seek=100 conv=notrunc 2> /dev/null
  rm -f "$b/Data/Nat/Basic.trace"
  run "$fs P2 with a changed source" P2
  same "P2, project" "$q"
  same "P2, tree" "$(treeroot)"
  clean "$p"
fi

if want busy; then
  echo "### project 1 changes while project 2 makes the tree"
  run "$fs busy: P1" P1 > /dev/null
  clean "$q"
  rm -f "$M/stop"
  python3 -I "$here/edit.py" "$p/.lake/packages" "$M/stop" > "$M/edits.txt" &
  epid=$!
  timed "$fs P2 while P1 gets edits" "$q" env ZAN_LINK_MODE=clone "$zan" cache get
  touch "$M/stop"
  wait "$epid"
  echo "  changes in P1 during P2: $(cat "$M/edits.txt")"
  same "P2, project" "$q"
  same "P2, tree" "$(treeroot)"
  ALT=${ALT:-v4.36.0}
  alt=$M/alt
  if "$zan" new "$alt" --mathlib="$ALT" > "$M/alt.txt" 2>&1; then
    python3 -I "$here/digest.py" "$alt" content > "$M/alt-ref.txt"
    run "$fs busy: P1" P1 > /dev/null
    clean "$q"
    # P1 moves to the other Mathlib, as `lake update` does, and gets its
    # cache while P2 clones it.
    for d in "$alt"/.lake/packages/*/; do
      n=$(basename "$d")
      mkdir -p "$p/.lake/packages/$n"
      rsync -a --delete --exclude '/.lake/' "$d" "$p/.lake/packages/$n/"
    done
    cp "$alt"/lake-manifest.json "$alt"/lean-toolchain "$p/"
    (cd "$p" && ZAN_LINK_MODE=clone "$zan" cache get > "$M/alt-get.txt" 2>&1; echo "exit=$?" >> "$M/alt-get.txt") &
    gpid=$!
    timed "$fs P2 while P1 gets the cache of Mathlib $ALT" "$q" env ZAN_LINK_MODE=clone "$zan" cache get
    wait "$gpid"
    echo "  P1: $(tail -1 "$M/alt-get.txt")"
    same "P2, project" "$q"
    same "P2, tree" "$(treeroot)"
    python3 -I "$here/digest.py" "$p" content > "$M/cmp.txt"
    if cmp -s "$M/alt-ref.txt" "$M/cmp.txt"; then
      echo "  P1 has the same files as a new project with Mathlib $ALT"
    else
      BAD=1
      echo "  P1 DIFFERS from a new project with Mathlib $ALT"
      diff "$M/alt-ref.txt" "$M/cmp.txt" | head -6 | sed 's/^/    /' || true
    fi
    # P1 goes back to the Mathlib of the reference.
    for d in "$ref"/.lake/packages/*/; do
      rsync -a --delete --exclude '/.lake/' "$d" "$p/.lake/packages/$(basename "$d")/"
    done
    cp "$ref"/lake-manifest.json "$ref"/lean-toolchain "$p/"
    clean "$p"
    rm -rf "$alt"
  else
    echo "  no project with Mathlib $ALT: $(tail -2 "$M/alt.txt")"
  fi
fi

if want lake; then
  echo "### real Lake: lake build --no-build Mathlib"
  need_tree
  run "$fs lake P3" P3 > /dev/null
  lake=$(cd "$r" && "$zan" toolchain which lake 2> /dev/null) || true
  [ -x "$lake" ] || lake=$({ find -L "$store" -path '*/bin/lake' -type f || true; } | sed -n 1p)
  echo "lake: $lake"
  python3 -I "$here/digest.py" "$(treeroot)" full > "$M/tree-before.txt"
  for d in "$q" "$r"; do
    timed "$fs lake build --no-build Mathlib in $(basename "$d")" "$d" "$lake" build --no-build Mathlib
    tail -2 "$M/out.txt" | sed 's/^/    /'
    grep -q 'exit=0' "$M/last.txt" || BAD=1
  done
  python3 -I "$here/digest.py" "$(treeroot)" full > "$M/tree-after.txt"
  if cmp -s "$M/tree-before.txt" "$M/tree-after.txt"; then
    echo "  the tree has the same bytes, modes, inodes and mtimes after Lake"
  else
    BAD=1
    echo "  the tree CHANGED after Lake"
  fi
fi

if want chmod; then
  echo "### chmod and write in one project"
  need_tree
  run "$fs chmod P2" P2 > /dev/null
  run "$fs chmod P3" P3 > /dev/null
  python3 -I "$here/digest.py" "$(treeroot)" full > "$M/tree-before.txt"
  b=$q/.lake/packages/mathlib/.lake/build/lib/lean/Mathlib
  chmod 0444 "$b/Order/Basic.olean"
  chmod 0600 "$b/Order/Basic.trace"
  printf 'Z' | dd of="$b/Logic/Basic.olean" bs=1 seek=100 conv=notrunc 2> /dev/null
  printf 'x' >> "$b/Data/Nat/Basic.ilean"
  python3 -I "$here/digest.py" "$(treeroot)" full > "$M/tree-after.txt"
  if cmp -s "$M/tree-before.txt" "$M/tree-after.txt"; then
    echo "  the tree has the same bytes, modes, inodes and mtimes"
  else
    BAD=1
    echo "  the tree CHANGED"
    diff "$M/tree-before.txt" "$M/tree-after.txt" | head -6 | sed 's/^/    /' || true
  fi
  same "P3, the other project" "$r"
  python3 -I "$here/digest.py" "$q" content > "$M/cmp.txt"
  echo "  P2, the changed project: $(diff "$M/ref.txt" "$M/cmp.txt" | grep -c '^>' || true) changed files"
  timed "$fs zan cache get in the changed project" "$q" env ZAN_LINK_MODE=clone "$zan" cache get
  python3 -I "$here/digest.py" "$q" content > "$M/cmp.txt"
  echo "  after the get: $(diff "$M/ref.txt" "$M/cmp.txt" | grep -c '^>' || true) files differ from the reference"
  diff "$M/ref.txt" "$M/cmp.txt" | grep '^>' | head -4 | sed 's/^/    /' || true
fi

if want kill; then
  echo "### kill -9 and the next run"
  set -m
  # killrun LABEL DIR FRACTION BASE-SECONDS COMMAND...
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
    echo "  after the kill: tree $([ -n "$(treeroot)" ] && echo complete || echo none), source notes $(sources)"
    left "$dir"
    timed "$label: next run" "$dir" "$@"
    grep -q 'exit=0' "$M/last.txt" || BAD=1
  }
  wall() { sed -n 's/.* wall=\([0-9.]*\)s.*/\1/p' "$M/last.txt"; }
  run "$fs base P1" P1
  a=$(wall)
  for f in 0.5; do
    clean "$p"
    notree
    killrun "$fs kill P1 at $f" "$p" "$f" "$a" env ZAN_LINK_MODE=clone "$zan" cache get
    same "project" "$p"
  done
  run "$fs base P1" P1 > /dev/null
  run "$fs base P2" P2
  x=$(wall)
  for f in 0.1 0.3 0.5 0.7 0.9; do
    run "$fs P1 before the kill" P1 > /dev/null
    clean "$q"
    killrun "$fs kill P2 at $f" "$q" "$f" "$x" env ZAN_LINK_MODE=clone "$zan" cache get
    same "project" "$q"
    same "tree" "$(treeroot)"
  done
  need_tree
  run "$fs base P3" P3
  y=$(wall)
  for f in 0.2 0.4 0.6 0.8; do
    clean "$r"
    killrun "$fs kill P3 at $f" "$r" "$f" "$y" env ZAN_LINK_MODE=clone "$zan" cache get
    same "project" "$r"
    same "tree" "$(treeroot)"
  done
  set +m
fi

if want damage; then
  echo "### a damaged tree"
  for how in remove longer samesize; do
    need_tree
    t=$(treeroot)
    f=$t/.lake/packages/mathlib/.lake/build/lib/lean/Mathlib/Order/Basic.olean
    chmod u+w "$f"
    case $how in
      remove) rm -f "$f" ;;
      longer) printf 'x' >> "$f" ;;
      samesize) printf 'Z' | dd of="$f" bs=1 seek=100 conv=notrunc 2> /dev/null ;;
    esac
    run "$fs P3 after a tree file got $how" P3
    same "project" "$r"
    if [ "$how" = samesize ]; then
      echo "  (the check before use reads names and sizes only, so it does not see a change of one byte)"
      notree
    else
      same "tree" "$(treeroot)"
    fi
  done
fi

if want moved; then
  echo "### P1 was moved before P2"
  run "$fs moved P1" P1 > /dev/null
  mv "$p" "$M/p-moved"
  run "$fs P2 with P1 moved" P2
  same "P2, project" "$q"
  echo "  source notes: $(sources)"
  mv "$M/p-moved" "$p"
  run "$fs P3 after that" P3
  same "P3, project" "$r"
  same "tree" "$(treeroot)"
fi

if want two; then
  echo "### two zan at once"
  run "$fs two: P1" P1 > /dev/null
  clean "$q"
  clean "$r"
  (cd "$q" && ZAN_LINK_MODE=clone "$zan" cache get > "$M/two-q.txt" 2>&1; echo "q exit=$?" > "$M/two-q-exit.txt") &
  (cd "$r" && ZAN_LINK_MODE=clone "$zan" cache get > "$M/two-r.txt" 2>&1; echo "r exit=$?" > "$M/two-r-exit.txt") &
  wait
  cat "$M/two-q-exit.txt" "$M/two-r-exit.txt" | sed 's/^/  /'
  grep -h -iE 'tree|wait|clone' "$M/two-q.txt" "$M/two-r.txt" | head -6 | sed 's/^/    out: /' || true
  same "q" "$q"
  same "r" "$r"
  same "tree" "$(treeroot)"
fi

if want full && [ "$os" = Linux ]; then
  echo "### full disk"
  # fill KIB: leave about KIB free on the file system.
  fill() {
    local free
    free=$(python3 -I -c 'import os,sys; s=os.statvfs(sys.argv[1]); print(s.f_bavail*s.f_frsize>>10)' "$M")
    if [ "$free" -gt "$1" ]; then fallocate -l "$(((free - $1) * 1024))" "$M/filler" || true; fi
    flush
    echo "  free before the run: $(python3 -I -c 'import os,sys; s=os.statvfs(sys.argv[1]); print(s.f_bavail*s.f_frsize>>20)' "$M") MiB"
  }
  for kib in 61440 1024; do
    run "$fs full: P1" P1 > /dev/null
    clean "$q"
    fill "$kib"
    timed "$fs full: P2 with $((kib >> 10)) MiB free" "$q" env ZAN_LINK_MODE=clone "$zan" cache get
    tail -2 "$M/out.txt" | sed 's/^/    /'
    if grep -q 'exit=0' "$M/last.txt"; then same "project" "$q"; fi
    same "tree" "$(treeroot)"
    rm -f "$M/filler"
    flush
    timed "$fs full: P2 again with space" "$q" env ZAN_LINK_MODE=clone "$zan" cache get
    same "project" "$q"
    same "tree" "$(treeroot)"
  done
  need_tree
  for kib in 1024 0; do
    clean "$r"
    fill "$kib"
    timed "$fs full: P3 with $((kib >> 10)) MiB free" "$r" env ZAN_LINK_MODE=clone "$zan" cache get
    tail -2 "$M/out.txt" | sed 's/^/    /'
    if grep -q 'exit=0' "$M/last.txt"; then same "project" "$r"; fi
    same "tree" "$(treeroot)"
    rm -f "$M/filler"
    flush
    timed "$fs full: P3 again with space" "$r" env ZAN_LINK_MODE=clone "$zan" cache get
    same "project" "$r"
    same "tree" "$(treeroot)"
  done
fi

df -k "$M"
echo '```'
if [ "$BAD" = 1 ]; then echo "SOME CHECKS FAILED"; exit 1; fi
