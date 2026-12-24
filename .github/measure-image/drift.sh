#!/usr/bin/env bash
# How much of the Mathlib cache is new for another commit?
# Usage: drift.sh ZAN BASE OTHER...
set -u
Z=$1; shift
W=$(mktemp -d); cd "$W" || exit
one() {
    export ZAN_CACHE_DIR="$W/s-$1"
    "$Z" new "$W/p" --mathlib="$1" --no-artifacts > "$W/log" 2>&1
    (cd "$W/p" && cp .lake/packages/mathlib/lean-toolchain lean-toolchain && "$Z" cache get) >> "$W/log" 2>&1 || { tail -20 "$W/log"; rm -rf "$W/p"; return 1; }
    grep -E '^(Got|Installed)' "$W/log"
    echo "lean-toolchain: $(cat "$W/p/lean-toolchain")"
    find "$ZAN_CACHE_DIR" -name '*.ltar' -printf '%f %s\n' | sort > "$W/$1.ltar"
    (cd "$W/p/.lake/packages" && find . -name .git -prune -o -type f \( -name '*.olean*' -o -name '*.ilean' -o -name '*.ir*' -o -name '*.c' \) -print0 | xargs -0 -P4 -n200 sha256sum | cut -c1-64 | sort -u) > "$W/$1.sha"
    du -sm "$ZAN_CACHE_DIR"/* | sort -rn | head -8
    rm -rf "$W/p" "$ZAN_CACHE_DIR"
}
base=$1
for rev in "$@"; do
    echo "== $rev"
    one "$rev" || continue
    awk '{n++; s+=$2} END {printf "ltar files %d, %.1f MB\n", n, s/1e6}' "$W/$rev.ltar"
    [ "$rev" = "$base" ] && continue
    comm -13 "$W/$base.ltar" "$W/$rev.ltar" | awk '{n++; s+=$2} END {printf "RESULT '"$rev"': new ltar files %d, %.1f MB\n", n, s/1e6}'
    echo "RESULT $rev: new unpacked files $(comm -13 "$W/$base.sha" "$W/$rev.sha" | wc -l) of $(wc -l < "$W/$rev.sha")"
done
