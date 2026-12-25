#!/usr/bin/env bash
# For each Mathlib tag in the arguments: `zan cache get`, then a check that
# Mathlib's own program wants the same .ltar names (names.py). The script
# checks all tags and fails at the end if one failed.
set -uo pipefail

here=$(cd "$(dirname "$0")" && pwd)
failed=()
for tag in "$@"; do
  echo "::group::Mathlib $tag"
  dir=$RUNNER_TEMP/n/$tag
  if (
    set -euo pipefail
    git clone --quiet --depth 1 --branch "$tag" https://github.com/leanprover-community/mathlib4 "$dir/m"
    cd "$dir/m"
    toolchain=$(cat lean-toolchain)
    zan toolchain install "$toolchain"
    lake=$(zan toolchain which lake)
    "$lake" build cache > "$dir/build.log" 2>&1 || { tail -50 "$dir/build.log"; exit 1; }
    MATHLIB_CACHE_DIR="$dir/zan" zan --json cache get > "$dir/zan.json" || { cat "$dir/zan.json"; exit 1; }
    python3 -I "$here/check.py" unpack "$dir/zan.json"
    python3 -I "$here/names.py" copy "$dir/zan" "$dir/lake"
    MATHLIB_CACHE_DIR="$dir/lake" "$lake" exe cache get-
    MATHLIB_CACHE_DIR="$dir/lake" "$lake" exe cache clean
    python3 -I "$here/names.py" cmp "$dir/zan" "$dir/lake"
  ); then
    result="$tag: SAME NAMES"
  else
    result="$tag: FAILED"
    failed+=("$tag")
  fi
  echo "::endgroup::"
  echo "$result"
  echo "$result" >> "$RUNNER_TEMP/names.txt"
  zan toolchain uninstall "$(cat "$dir/m/lean-toolchain" 2>/dev/null || echo none)" > /dev/null 2>&1 || true
  rm -rf "$dir"
done
echo "== Summary"
cat "$RUNNER_TEMP/names.txt"
if [ "${#failed[@]}" -gt 0 ]; then
  echo "::error::names differ or the check failed for: ${failed[*]}"
  exit 1
fi
