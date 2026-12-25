#!/bin/bash
# names.sh ZAN LEAN NAME... : can a project with Mathlib and this name build?
zan=$1; lean=$2; shift 2
"$zan" toolchain install "$lean" > /dev/null 2>&1
T=$(dirname "$(dirname "$("$zan" +"$lean" toolchain which lean 2>/dev/null || "$zan" toolchain which lean)")")
export PATH="$T/bin:$PATH"; lean --version
try() {
  echo "::group::$n: $*"; timeout 900 "$@" > ~/log 2>&1; r=$?
  tail -25 ~/log; echo "::endgroup::"; echo "RESULT $n: $*: exit $r"
}
for n in "$@"; do
  rm -rf ~/names; mkdir ~/names; cd ~/names || exit 1
  try "$zan" new "$n" --mathlib="$lean"
  cd "$n" || continue
  lib=$(sed -n '/lean_lib/,/name/s/^name = "\(.*\)"/\1/p' lakefile.toml); echo "lib $lib"
  sed -n '/lean_lib/,$p' lakefile.toml
  try lake build
  printf 'import Mathlib\ntheorem x : (2 : ℝ) + 2 = 4 := by norm_num\n' > "$lib/Basic.lean"
  try lake build
  try "$zan" build
  try "$zan" cache get
  # The command of the Mathlib documentation.
  try lake exe cache lookup Mathlib.Init
  try lake exe cache get Mathlib.Init
  try lake build
done
