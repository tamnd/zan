#!/usr/bin/env bash
set -u
Z=$1 LEAN=$2; export ZAN_CACHE_DIR="$HOME/store"
"$Z" new ~/base --mathlib="$LEAN" > /dev/null 2>&1; cd ~/base || exit
T=$(dirname "$(dirname "$("$Z" toolchain which lake)")"); export PATH="$T/bin:$PATH"
F=(ir/Mathlib/RingTheory/Ideal/Basis.c lib/lean/Mathlib/CategoryTheory/Limits/Shapes/Pullback/IsPullback/Kernels.ilean lib/lean/Mathlib/Algebra/Group/Commutator.olean lib/lean/Mathlib/Analysis/InnerProductSpace/Projection/Submodule.ir.sig lib/lean/Mathlib/Geometry/Manifold/Riemannian/Basic.ir)
B=.lake/packages/mathlib/.lake/build
show() { echo "== $1"; for f in "${F[@]}"; do stat -c '%a %s %y' "$B/$f.hash" | cut -c1-60; xxd "$B/$f.hash"; stat -c '%y' "$B/$f"; done; }
show before
echo "== lengths of the hash files"; find "$B" -name '*.hash' -printf '%s\n' | sort | uniq -c
echo "== leading zeros"; find "$B" -name '*.hash' -print0 | xargs -0 grep -L -E '^[0-9a-f]{16}$' | wc -l; find "$B" -name '*.hash' -print0 | xargs -0 grep -l -E '^000' | wc -l; find "$B" -name '*.hash' -print0 | xargs -0 grep -l -E '^[0-9]{16}$' | wc -l
cp -r "$B" /tmp/old; echo 'import Mathlib' > Base.lean; lake build > /dev/null 2>&1; echo "lake build: $?"
show after
diff -rq /tmp/old "$B" | head
"$T/bin/leantar" --version
echo "== zan sync with no .ltar files, online"
find "$ZAN_CACHE_DIR" -name '*.ltar' -delete; "$Z" sync; echo "exit $?"
echo "== a second zan sync"; "$Z" sync; echo "exit $?"
echo "== the name mathlib"
cd /tmp && mkdir n && cd n && "$Z" new mathlib --mathlib="$LEAN" --no-artifacts; echo "exit $?"; mkdir l && cd l && lake new mathlib math; echo "exit $?"; cat mathlib/lakefile.toml
