#!/bin/sh
# link.sh WORK VERSION...: build the project `link` with Lake VERSION and put
# the traces, the hashes and the logs in WORK/out/vVERSION/link.
set -eu
work=$1
shift
here=$(cd "$(dirname "$0")" && pwd)
mkdir -p "$work/out"
for v in "$@"; do
  d="lean-$v-linux"
  tc="$work/tc/$d"
  mkdir -p "$work/tc"
  curl -fsSL --retry 5 -o "$work/tc/$d.tar.zst" \
    "https://github.com/leanprover/lean4/releases/download/v$v/$d.tar.zst"
  tar --zstd -xf "$work/tc/$d.tar.zst" -C "$work/tc"
  rm "$work/tc/$d.tar.zst"
  out="$work/out/v$v/link"
  src="$work/src/v$v/link"
  mkdir -p "$out" "$work/src/v$v"
  cp -R "$here/projects/link" "$src"
  build() {
    (cd "$src" && PATH="$tc/bin:$PATH" lake build -v Link Exp Dbg)
  }
  build > "$out/build.log" 2>&1 || echo "build failed: $?" >> "$out/build.log"
  # Build again: each object file and each library must be up to date.
  build > "$out/rebuild.log" 2>&1 || echo "build failed: $?" >> "$out/rebuild.log"
  (cd "$src" && find . \( -name '*.lean' -o -name 'lakefile.*' -o -name '*.trace' \
    -o -name '*.hash' -o -name 'lake-manifest.json' \) -print | tar -cf - -T -) | tar -xf - -C "$out"
  (cd "$src" && find .lake/build -type f | LC_ALL=C sort) > "$out/files.txt"
  echo "v$v: $(find "$out" -name '*.o*.trace' | wc -l) object traces, $(find "$out" -name '*.a*.trace' | wc -l) library traces, $(grep -c failed "$out/build.log" || true) failed"
  rm -rf "$tc"
done
