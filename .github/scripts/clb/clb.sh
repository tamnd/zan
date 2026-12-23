#!/bin/bash
# Temporary: the Mathlib build files of a first and a second project:
# unpack, hard links and clones, isolation and fallback. Not for main.
# Arguments: fs workdir zan clonebench keep-store
set -euo pipefail
fs=$1 M=$2 zan=$3 cb=$4 keep=$5
LEAN=${LEAN:-v4.37.1}
here=$(cd "$(dirname "$0")" && pwd)
os=$(uname -s)
store=$M/store p1=$M/p1 p2=$M/p2 p3=$M/p3
export ZAN_HOME=$M/home ZAN_CACHE_DIR=$store
unset ZAN_LINK_MODE
used() { python3 -I -c 'import os,sys; s=os.statvfs(sys.argv[1]); print((s.f_blocks-s.f_bfree)*s.f_frsize>>10)' "$M"; }
now() { python3 -I -c 'import time; print(f"{time.time():.3f}")'; }
flush() {
  sync
  if [ "$fs" = btrfs ]; then sudo btrfs filesystem sync "$M" > /dev/null; sleep 2; sync; fi
}
drop() {
  sync
  if [ "$os" = Darwin ]; then sudo purge; else echo 3 | sudo tee /proc/sys/vm/drop_caches > /dev/null; fi
}
# clean DIR: remove the build trees and the zan record of a project.
clean() {
  sudo chmod -R u+w "$1"/.lake/packages/*/.lake/build 2>/dev/null || true
  sudo rm -rf "$1"/.lake/packages/*/.lake/build "$1/.lake/zan/mathlib-tree-v1"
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
if [ "$os" = Linux ]; then clone=ficlone; else clone=clonedir; fi
# A: unpack into the store tree, seal it, clone it into the project.
first_a='cd "$3" && "$1" cache get && "$2" seal 8 "$3" "$3" && "$2" "$5" 8 "$3" "$4"'
# B: unpack into the project, clone it into the store tree, seal that.
first_b='cd "$4" && "$1" cache get && "$2" "$5" 8 "$4" "$3" && "$2" seal 8 "$3" "$3"'
run() {
  local label=$1 m=$2
  case $m in
    unpack) timed "$label" "$p2" "$zan" cache get ;;
    firstA)
      if [ "$os" = Linux ]; then c=ficlone; else c=clonedirw; fi
      timed "$label" "$M" bash -c "$first_a" _ "$zan" "$cb" "$p3" "$p2" "$c" ;;
    firstB) timed "$label" "$M" bash -c "$first_b" _ "$zan" "$cb" "$p3" "$p2" "$clone" ;;
    firsthl | zanlink) timed "$label" "$p2" env ZAN_LINK_MODE=hardlink "$zan" cache get ;;
    clonedirw) timed "$label" "$M" "$cb" clonedirw 8 "$p1" "$p2" ;;
    clonefilew*) timed "$label" "$M" "$cb" clonefilew "${m#clonefilew}" "$p1" "$p2" ;;
    ficlone*) timed "$label" "$M" "$cb" ficlone "${m#ficlone}" "$p1" "$p2" ;;
  esac
  { grep -E 'secs=|Got the|unpacked|linked' "$M/out.txt" || true; } | tr '\n' ' ' | sed 's/^/  out: /'
  echo
}
echo "## $fs"
echo '```'
df -k "$M"
mkdir -p "$store"
cp -a "$keep"/toolchains* "$store/"
flush
timed "$fs first-project default (zan new, with download)" "$M" "$zan" new "$p1" --mathlib="$LEAN"
timed "$fs second-project default (zan new)" "$M" "$zan" new "$p2" --mathlib="$LEAN"
"$zan" new "$p3" --mathlib="$LEAN" > /dev/null 2>&1
clean "$p3"
# p1 stands for the store tree from now on: seal it as zan does.
"$cb" seal 8 "$p1" "$p1"
ls -ld "$p1/.lake/packages/mathlib/.lake/build/lib" "$p1/.lake/packages/mathlib/.lake/build/lib/lean/Mathlib/Order/Basic.olean"
olean=.lake/packages/mathlib/.lake/build/lib/lean/Mathlib/Order/Basic.olean

echo "### fallback probes"
if [ "$os" = Linux ]; then
  t=$RUNNER_TEMP/probe
  mkdir -p "$t" /dev/shm/clbprobe
  echo x > "$t/a"
  echo x > /dev/shm/clbprobe/a
  echo "ext4 to ext4: $("$cb" probe 1 "$t/a" "$t/b")"
  echo "tmpfs to tmpfs: $("$cb" probe 1 /dev/shm/clbprobe/a /dev/shm/clbprobe/b)"
  echo "$fs to ext4: $("$cb" probe 1 "$p1/$olean" "$t/c")"
  echo "$fs to $fs: $("$cb" probe 1 "$p1/$olean" "$M/probe.olean")"
  ls -l "$M/probe.olean"
  rm -rf "$t" /dev/shm/clbprobe "$M/probe.olean"
  # zan today, with the store on $fs and the project on ext4.
  timed "$fs store, ext4 project, ZAN_LINK_MODE=hardlink zan -v new" "$RUNNER_TEMP" \
    env ZAN_LINK_MODE=hardlink "$zan" -v new "$RUNNER_TEMP/p4" --mathlib="$LEAN"
  { grep -inE 'link|unpack|hard|device|clone|Got the' "$M/out.txt" || true; } | head -10
  rm -rf "$RUNNER_TEMP/p4"
else
  dev=$(hdiutil attach -nomount ram://262144 | awk '{print $1}')
  diskutil erasevolume HFS+ clbhfs "$dev" > /dev/null
  dev2=$(hdiutil attach -nomount ram://262144 | awk '{print $1}')
  diskutil erasevolume APFS clbapfs "$dev2" > /dev/null || echo "no APFS ram disk"
  echo x > /Volumes/clbhfs/a
  echo "HFS+ to HFS+: $("$cb" probe 1 /Volumes/clbhfs/a /Volumes/clbhfs/b)"
  echo "APFS data volume to HFS+: $("$cb" probe 1 "$p1/$olean" /Volumes/clbhfs/c)"
  if [ -d /Volumes/clbapfs ]; then
    echo "APFS data volume to another APFS volume: $("$cb" probe 1 "$p1/$olean" /Volumes/clbapfs/c)"
    mkdir -p /Volumes/clbapfs/d && echo x > /Volumes/clbapfs/d/a
    echo "APFS volume to the same volume: $("$cb" probe 1 /Volumes/clbapfs/d/a /Volumes/clbapfs/d/b)"
    mkdir -p "$M/small" && echo x > "$M/small/a"
    echo "directory, APFS data volume to another APFS volume: $("$cb" clonetree 1 "$M/small" /Volumes/clbapfs/small | tr '\n' ' ')"
  fi
  hdiutil detach "$dev" > /dev/null || true
  hdiutil detach "$dev2" > /dev/null || true

  echo "### clonefile(2) of a directory: limits"
  x=$M/xa
  mkdir -p "$x/src/sub"
  echo data > "$x/src/sub/f"
  xattr -w com.zan.test value "$x/src/sub/f"
  chmod +a "everyone deny delete" "$x/src/sub/f"
  chmod 0444 "$x/src/sub/f"
  chmod 0555 "$x/src/sub"
  echo "into a new path: $("$cb" clonetree 1 "$x/src" "$x/dst" | tr '\n' ' ')"
  ls -le@ "$x/src/sub/f" "$x/dst/sub/f" || true
  ls -ld "$x/dst/sub"
  mkdir -p "$x/empty"
  echo "onto an empty directory: $("$cb" clonetree 1 "$x/src" "$x/empty" | tr '\n' ' ')"
  echo "onto an existing tree: $("$cb" clonetree 1 "$x/src" "$x/dst" | tr '\n' ' ')"
  sudo "$cb" clonetree 1 "$x/src" "$x/rootdst" | sed 's/^/as root: /'
  ls -ln "$x/src/sub/f" "$x/rootdst/sub/f"
  chmod -R u+w "$x" 2>/dev/null || sudo chmod -R u+w "$x"
  sudo rm -rf "$x"

  echo "### clonefile(2) of a directory: kill -9 in the middle"
  tree=$p1/.lake/packages/mathlib/.lake/build
  total=$(find "$tree" | wc -l)
  echo "entries in the source tree: $total"
  for d in 0.5 1.5 3; do
    k=$M/kill-$d
    t0=$(now)
    "$cb" clonetree 1 "$tree" "$k" > /dev/null &
    pid=$!
    sleep "$d"
    t1=$(now)
    kill -9 "$pid" 2>/dev/null && echo "kill after ${d}s sent" || echo "kill after ${d}s: the call had ended"
    wait "$pid" 2>/dev/null || true
    t2=$(now)
    n=$({ find "$k" 2>/dev/null || true; } | wc -l)
    echo "kill after ${d}s: the process ended $(python3 -I -c "print(f'{$t2-$t1:.3f}')")s after the kill ($(python3 -I -c "print(f'{$t2-$t0:.3f}')")s in all); entries at the target: $n of $total"
    sudo chmod -R u+w "$k" 2>/dev/null || true
    sudo rm -rf "$k"
  done

  echo "### isolation"
  clean "$p2"
  lake=$(cd "$p2" && "$zan" toolchain which lake) || true
  [ -x "$lake" ] || lake=$({ find -L "$store" -path '*/bin/lake' -type f || true; } | sed -n 1p)
  [ -x "$lake" ] || { echo "isolation: no lake found"; exit 1; }
  echo "lake: $lake"
  "$cb" clonedir 1 "$p1" "$p2"
  "$cb" mtimes 1 "$p1" "$p2" | sed 's/^/clonedir: /' || true
  ls -l "$p2/$olean"
  python3 -I "$here/digest.py" "$p1" full > "$M/before.txt"
  python3 -I "$here/digest.py" "$p1" stat > "$M/before-stat.txt"
  wc -l < "$M/before.txt"
  src=$p2/.lake/packages/mathlib/Mathlib/Order/Basic.lean
  cp -p "$src" "$M/Basic.lean.keep"
  edit() { printf '\ntheorem zanCloneIsolation%s : True := trivial\n' "$1" >> "$src"; }
  same() {
    python3 -I "$here/digest.py" "$p1" "$1" > "$M/after.txt"
    if cmp -s "$M/before$2.txt" "$M/after.txt"; then
      echo "isolation ($3): the trees of p1 have the same bytes, inodes, mtimes, sizes, modes and links ($1)"
    else
      echo "isolation ($3): the trees of p1 CHANGED"
      diff "$M/before$2.txt" "$M/after.txt" | head -20 || true
    fi
  }
  build() {
    local label=$1
    shift
    timed "$fs isolation: $label" "$p2" "$@" "$lake" build Mathlib.Order.Basic
    tail -4 "$M/out.txt"
    shasum -a 256 "$p1/$olean" "$p2/$olean" | awk '{print "  " $1}' | uniq -c
  }
  edit 1
  build "1 sealed clone (0444), no chmod, lake build"
  timed "$fs isolation: unseal the clone (u+w, 8 threads)" "$M" "$cb" unseal 8 "$p2" "$p2"
  cat "$M/out.txt"
  build "2 lake build"
  timed "$fs isolation: 3 lake build --rehash" "$p2" "$lake" build --rehash Mathlib.Order.Basic
  tail -3 "$M/out.txt"
  edit 4
  build "4 artifact cache on" env LAKE_ARTIFACT_CACHE=true LAKE_CACHE_DIR="$M/lakecache"
  edit 5
  build "5 as root, artifact cache on" sudo env PATH="$PATH" HOME="$M/roothome" LAKE_ARTIFACT_CACHE=true LAKE_CACHE_DIR="$M/rootlakecache"
  edit 6
  build "6 as root" sudo env PATH="$PATH" HOME="$M/roothome"
  for f in "$olean" .lake/packages/mathlib/.lake/build/lib/lean/Mathlib/Order/Basic.trace \
    .lake/packages/mathlib/.lake/build/lib/lean/Mathlib/Logic/Basic.olean \
    .lake/packages/mathlib/.lake/build/lib/lean/Mathlib/Logic/Basic.olean.hash; do
    [ -e "$p2/$f" ] || continue
    sudo chmod u+w "$p2/$f"
    sudo sh -c 'printf zan >> "$1"' _ "$p2/$f"
  done
  echo "root appended to 4 files of p2"
  same stat -stat "after the builds and the root writes"
  timed "$fs isolation: delete the trees of p2" "$M" sudo rm -rf "$p2/.lake/packages/mathlib/.lake/build"
  same full "" "after the delete"
  cp -p "$M/Basic.lean.keep" "$src"
  clean "$p2"
fi

echo "### root writes into a clone"
clean "$p2"
if [ "$os" = Linux ]; then "$cb" ficlone 8 "$p1" "$p2" > /dev/null; else "$cb" clonedirw 8 "$p1" "$p2" > /dev/null; fi
ls -l "$p2/$olean"
a=$(shasum -a 256 < "$p1/$olean")
printf zan >> "$p2/$olean"
sudo sh -c 'printf zan >> "$1"' _ "$p2/$olean"
b=$(shasum -a 256 < "$p1/$olean")
if [ "$a" = "$b" ]; then echo "root write: the source olean did not change"; else echo "root write: the source olean CHANGED"; fi

echo "### rounds"
if [ "$os" = Linux ]; then
  methods="unpack firstA firstB firsthl zanlink ficlone8"
else
  methods="unpack firstA firstB clonedirw clonefilew8"
fi
for r in 1 2 3; do
  order=$methods
  if [ $((r % 2)) = 0 ]; then order=$(echo "$methods" | awk '{for (i = NF; i > 0; i--) printf "%s ", $i}'); fi
  for kind in cold warm; do
    for m in $order; do
      case $m in first*) [ "$kind" = warm ] || continue ;; esac
      clean "$p2"
      case $m in firstA | firstB) clean "$p3" ;; esac
      if [ "$m" = firsthl ]; then
        chmod -R u+w "$store/mathlib-trees-v1" 2>/dev/null || true
        rm -rf "$store/mathlib-trees-v1"
        flush
      fi
      if [ "$kind" = cold ]; then drop; fi
      run "$fs r$r $kind $m" "$m"
      if [ "$r$kind" = 1warm ]; then
        "$cb" mtimes 1 "$p1" "$p2" | sed "s/^/  $m mtimes vs p1: /" || true
        ls -l "$p2/$olean" | sed 's/^/  /'
      fi
    done
  done
done
df -k "$M"
echo '```'
