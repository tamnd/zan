#!/usr/bin/env bash
# proof.sh ZAN LEAN : a sync with the build files and no .ltar files
set -u
Z=$1 LEAN=$2; export ZAN_CACHE_DIR="$HOME/store"
run() { local s=$EPOCHREALTIME; "$@" 2>&1 | tail -4; echo "RESULT $* : exit ${PIPESTATUS[0]}, $(python3 -c "print(round($EPOCHREALTIME-$s,2))") s"; }
sizes() { ls -la .lake/zan; wc -l .lake/zan/mathlib-unpacked-v1; }
cd ~; run "$Z" new base --mathlib="$LEAN"; cd ~/base || exit; sizes
echo "== the cost of the record, all in place"
rm .lake/zan/mathlib-cache-v1; run "$Z" cache get
rm .lake/zan/mathlib-cache-v1 .lake/zan/mathlib-unpacked-v1; run "$Z" cache get
rm .lake/zan/mathlib-cache-v1; run "$Z" cache get; sizes
echo "== no .ltar files, warm"
none() { find "$ZAN_CACHE_DIR" -name '*.ltar' -delete; }
none; run "$Z" sync --offline; run "$Z" sync --offline
echo "== no .ltar files, cold"
rm .lake/zan/mathlib-cache-v1; sync; echo 3 | sudo tee /proc/sys/vm/drop_caches > /dev/null; run "$Z" cache get --offline -v
echo "== a copy of the project"
cp -r ~/base ~/copy; cd ~/copy; run "$Z" sync --offline
B=.lake/packages/mathlib/.lake/build/lib/lean/Mathlib/Algebra/Group/Defs
echo "== one changed byte, same time"
rm .lake/zan/mathlib-cache-v1; touch -r $B.olean.private /tmp/t; printf 'X' | dd of=$B.olean.private bs=1 seek=5000 conv=notrunc status=none; touch -r /tmp/t $B.olean.private
run "$Z" sync --offline; run "$Z" sync; cmp $B.olean.private ~/base/$B.olean.private && echo "RESULT same file"
echo "== one removed file"
none; rm $B.ilean; run "$Z" sync --offline; run "$Z" sync; cmp $B.ilean ~/base/$B.ilean && echo "RESULT same file"
diff -rq ~/base/.lake/packages .lake/packages | head
echo "== an older zan made the project"
none; rm -r .lake/zan; run "$Z" sync --offline
