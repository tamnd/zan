#!/bin/sh
# exe.sh WORK OS VERSION...: build the executables of the project `exe` with
# Lake VERSION for OS (linux, darwin_aarch64, windows) and put the traces, the
# hashes and the logs in WORK/out/vVERSION/exe.
set -eu
work=$1 os=$2
shift 2
here=$(cd "$(dirname "$0")" && pwd)
mkdir -p "$work/out" "$work/tc"
for v in "$@"; do
  d="lean-$v-$os"
  tc="$work/tc/$d"
  curl -fsSL --retry 5 -o "$work/tc/$d.tar.zst" \
    "https://github.com/leanprover/lean4/releases/download/v$v/$d.tar.zst"
  (cd "$work/tc" && zstd -dc "$d.tar.zst" | tar -xf -)
  rm "$work/tc/$d.tar.zst"
  out="$work/out/v$v/exe"
  src="$work/src/v$v/exe"
  mkdir -p "$out" "$work/src/v$v"
  cp -R "$here/projects/exe" "$src"
  build() {
    (cd "$src" && PATH="$tc/bin:$PATH" lake build -v)
  }
  build > "$out/build.log" 2>&1 || echo "build failed: $?" >> "$out/build.log"
  # Build again: each object file and each executable must be up to date.
  build > "$out/rebuild.log" 2>&1 || echo "build failed: $?" >> "$out/rebuild.log"
  (cd "$src" && find . -type f \( -name '*.lean' -o -name 'lakefile.*' -o -name '*.trace' \
    -o -name '*.hash' -o -name 'lake-manifest.json' \) -print > "$work/list" \
    && tar -cf - -T "$work/list") | tar -xf - -C "$out"
  (cd "$src" && find .lake/build dep/.lake/build -type f | LC_ALL=C sort) > "$out/files.txt"
  echo "v$v: $(find "$out" -path '*/bin/*.trace' | wc -l) executables, $(grep -c failed "$out/build.log" || true) failed"
  for f in "$out"/.lake/build/bin/*.trace; do echo "== $f"; cat "$f"; echo; done
  tail -5 "$out/rebuild.log"
  rm -rf "$tc"
done
