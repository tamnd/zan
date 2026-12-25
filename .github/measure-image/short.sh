#!/usr/bin/env bash
# short.sh ZAN LEAN : the .hash files that Mathlib's own `lake exe cache get` writes
set -u
Z=$1 LEAN=$2; export ZAN_CACHE_DIR="$HOME/store" MATHLIB_CACHE_DIR="$HOME/mcache"
"$Z" new ~/base --mathlib="$LEAN" --no-artifacts 2>&1 | tail -3; cd ~/base || exit
T=$(dirname "$(dirname "$("$Z" toolchain which lake)")"); export PATH="$T/bin:$PATH"; unset ZAN_CACHE_DIR
which lake; lake exe cache get 2>&1 | tail -5; echo "RESULT lake exe cache get: ${PIPESTATUS[0]}"
B=.lake/packages/mathlib/.lake/build
echo "RESULT lengths of the .hash files:"; find "$B" -name '*.hash' -printf '%s\n' | sort | uniq -c
odd() { find "$B" -name '*.hash' -size -16c -printf '%s %P ' -exec cat {} \; -printf '\n'; }
odd | tee /tmp/before; ls ~/mcache | head -3; ls "$HOME/.cache/mathlib" 2>/dev/null | grep -v ltar | head
F=$(find "$B" -name '*.hash' -size -16c); for f in $F; do stat -c '%y %n' "${f%.hash}"; done | tee /tmp/t1
cp -r "$B" /tmp/old; echo 'import Mathlib' > Base.lean
lake build --no-build Mathlib 2>&1 | tail -3; echo "RESULT lake build --no-build Mathlib: ${PIPESTATUS[0]}"
lake build -v 2>&1 | grep -v Replayed | tail -5
for f in $F; do echo "$f: $(cat "$f")"; done; for f in $F; do stat -c '%y %n' "${f%.hash}"; done | diff /tmp/t1 - && echo "RESULT no file was built again"
diff -rq /tmp/old "$B" | head
