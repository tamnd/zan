#!/bin/bash
# Temporary: time and disk of the Mathlib build files of a second
# project: unpack, hard links and clones. Not for main.
# Arguments: fs workdir zan clonebench keep-store
set -euo pipefail
fs=$1 M=$2 zan=$3 cb=$4 keep=$5
LEAN=${LEAN:-v4.37.1}
here=$(cd "$(dirname "$0")" && pwd)
os=$(uname -s)
store=$M/store p1=$M/p1 p2=$M/p2
export ZAN_HOME=$M/home ZAN_CACHE_DIR=$store
unset ZAN_LINK_MODE
used() { python3 -I -c 'import os,sys; s=os.statvfs(sys.argv[1]); print((s.f_blocks-s.f_bfree)*s.f_frsize>>10)' "$M"; }
flush() {
  sync
  if [ "$fs" = btrfs ]; then sudo btrfs filesystem sync "$M" > /dev/null; sleep 2; sync; fi
}
drop() {
  sync
  if [ "$os" = Darwin ]; then sudo purge; else echo 3 | sudo tee /proc/sys/vm/drop_caches > /dev/null; fi
}
clean_p2() {
  chmod -R u+w "$p2"/.lake/packages/*/.lake/build 2>/dev/null || true
  rm -rf "$p2"/.lake/packages/*/.lake/build "$p2/.lake/zan/mathlib-tree-v1"
  flush
}
# timed LABEL CWD COMMAND...: one line with the time and the new disk.
timed() {
  local label=$1 cwd=$2 u0 u1
  shift 2
  u0=$(used)
  python3 -I "$here/measure.py" "$label" "$M/out.txt" "$cwd" "$@" | tr '\n' ' '
  flush
  u1=$(used)
  echo "disk=$(((u1 - u0) >> 10))MiB"
}
method() {
  case $1 in
    unpack) echo "$p2 $zan cache get" ;;
    zanlink) echo "$p2 env ZAN_LINK_MODE=hardlink $zan cache get" ;;
    clonedir) echo "$M $cb clonedir 1 $p1 $p2" ;;
    clonefile*) echo "$M $cb clonefile ${1#clonefile} $p1 $p2" ;;
    ficlone*) echo "$M $cb ficlone ${1#ficlone} $p1 $p2" ;;
    hardlink*) echo "$M $cb hardlink ${1#hardlink} $p1 $p2" ;;
  esac
}
echo "## $fs"
echo '```'
df -k "$M"
mkdir -p "$store"
cp -a "$keep"/toolchains* "$store/"
flush
timed "$fs first-project default (zan new, with download)" "$M" "$zan" new "$p1" --mathlib="$LEAN"
timed "$fs second-project default (zan new)" "$M" "$zan" new "$p2" --mathlib="$LEAN"
"$cb" mtimes 1 "$p1" "$p2" | sed 's/^/unpack vs unpack: /' || true
if [ "$os" = Linux ]; then
  clean_p2
  timed "$fs first-project hardlink (unpack into the store tree + links)" "$p2" env ZAN_LINK_MODE=hardlink "$zan" cache get
  tail -2 "$M/out.txt"
  methods="unpack zanlink ficlone1 ficlone4 ficlone16"
else
  methods="unpack clonedir clonefile1 clonefile4 clonefile8 hardlink8"
  # Isolation: a clone of the trees of p1 in p2, an edit, a build and a
  # rehash in p2, and the bytes of the trees of p1 before and after.
  clean_p2
  "$cb" clonedir 1 "$p1" "$p2"
  "$cb" mtimes 1 "$p1" "$p2" | sed 's/^/clonedir: /' || true
  digest() {
    (cd "$p1" && find .lake/packages/*/.lake/build -type f -print0 | sort -z | xargs -0 shasum -a 256)
    (cd "$p1" && find .lake/packages/*/.lake/build -print0 | sort -z | xargs -0 stat -f '%N %i %m %z %p %l')
  }
  digest > "$M/before.txt"
  bin=$(dirname "$(find "$store" -path '*/bin/lake' -type f | head -1)")
  src=$p2/.lake/packages/mathlib/Mathlib/Order/Basic.lean
  olean=.lake/packages/mathlib/.lake/build/lib/lean/Mathlib/Order/Basic.olean
  cp -p "$src" "$M/Basic.lean.keep"
  printf '\ntheorem zanCloneIsolation : True := trivial\n' >> "$src"
  timed "$fs isolation: lake build Mathlib.Order.Basic" "$p2" env PATH="$bin:$PATH" timeout 1200 lake build Mathlib.Order.Basic
  tail -3 "$M/out.txt"
  timed "$fs isolation: lake build --rehash Mathlib.Order.Basic" "$p2" env PATH="$bin:$PATH" timeout 1200 lake build --rehash Mathlib.Order.Basic
  tail -3 "$M/out.txt"
  digest > "$M/after.txt"
  if cmp -s "$M/before.txt" "$M/after.txt"; then echo "isolation: the trees of p1 have the same bytes, inodes, mtimes, sizes, modes and links"; else echo "isolation: the trees of p1 CHANGED"; diff "$M/before.txt" "$M/after.txt" | head -20 || true; fi
  if cmp -s "$p1/$olean" "$p2/$olean"; then echo "isolation: the olean of p2 did NOT change"; else echo "isolation: the olean of p2 changed (the build ran)"; fi
  wc -l < "$M/before.txt"
  cp -p "$M/Basic.lean.keep" "$src"
fi
for r in 1 2 3; do
  order=$methods
  if [ $((r % 2)) = 0 ]; then order=$(echo "$methods" | awk '{for (i = NF; i > 0; i--) printf "%s ", $i}'); fi
  for kind in cold warm; do
    for m in $order; do
      clean_p2
      if [ "$kind" = cold ]; then drop; fi
      read -r cwd cmd <<< "$(method "$m")"
      # shellcheck disable=SC2086
      timed "$fs r$r $kind $m" "$cwd" $cmd
      if [ "$r$kind" = 1cold ]; then
        tail -1 "$M/out.txt"
        "$cb" mtimes 1 "$p1" "$p2" | sed "s/^/$m: /" || true
      fi
    done
  done
done
df -k "$M"
echo '```'
