#!/usr/bin/env bash
# Build projects with Nix from the file of `zan export nix`.
#
# Usage: check.sh ZAN LEAN WORK [MATHLIB]
#
# ZAN is a zan binary, LEAN a Lean release and WORK an empty directory. The
# file normally gets zan from its release. Here each build gets ZAN, unless
# ZAN_RELEASED is set: then ZAN is a release, and Nix downloads it.
#
# 1. A project with a package from Git and an executable. The build must
#    give the program, and the program must have the right output.
# 2. A wrong proof must stop the build.
# 3. With MATHLIB, a tag of Mathlib: a project with a proof from Mathlib.
#    The build must not compile a module of Mathlib.
set -euo pipefail

zan=$(realpath "$1")
lean=$2
work=$3
mathlib=${4:-}
mkdir -p "$work"
work=$(realpath "$work")

args=()
if [ -z "${ZAN_RELEASED:-}" ]; then
  mkdir -p "$work/tool/bin"
  install -m755 "$zan" "$work/tool/bin/zan"
  args=(--arg zan "$(nix-store --add "$work/tool")")
fi

build() {
  time nix-build "$1/zan.nix" ${args[@]+"${args[@]}"} -o "$1-result" 2>&1 | tee "$1.log"
}

fault() {
  echo "FAULT: $*"
  exit 1
}

project() {
  mkdir -p "$1"
  echo "leanprover/lean4:$lean" >"$1/lean-toolchain"
}

echo "== 1: a package from Git and an executable"
app=$work/app
project "$app"
cat >"$app/lakefile.toml" <<EOF
name = "app"
defaultTargets = ["App", "tool"]

[[require]]
name = "Cli"
git = "https://github.com/leanprover/lean4-cli"
rev = "v4.37.0"

[[lean_lib]]
name = "App"

[[lean_exe]]
name = "tool"
root = "Main"
EOF
echo 'import Cli
theorem two : 1 + 1 = 2 := rfl' >"$app/App.lean"
echo 'import App
def main : IO Unit := IO.println "hello from Nix"' >"$app/Main.lean"
(
  cd "$app"
  "$zan" sync
  "$zan" export nix
  "$zan" export nix --check
  # Git on Windows can change the ends of the lines.
  perl -pe 's/\n/\r\n/' zan.nix >windows.nix
  "$zan" export nix --check --out windows.nix
  "$zan" export nix --out windows.nix
  rm windows.nix
  cat zan.nix
)
build "$app"
[ "$("$app-result/bin/tool")" = "hello from Nix" ] || fault "the program has another output"
[ -e "$app-result/lib/lean/App.olean" ] || fault "the build has no App.olean"

echo "== 2: a wrong proof"
echo 'theorem no : 1 + 1 = 3 := rfl' >>"$app/App.lean"
if build "$app"; then fault "a wrong proof built"; fi

if [ -n "$mathlib" ]; then
  echo "== 3: Mathlib $mathlib"
  math=$work/math
  project "$math"
  cat >"$math/lakefile.toml" <<EOF
name = "math"
defaultTargets = ["Math"]

[[require]]
name = "mathlib"
scope = "leanprover-community"
git = "https://github.com/leanprover-community/mathlib4"
rev = "$mathlib"

[[lean_lib]]
name = "Math"
EOF
  echo 'import Mathlib
example (a b : ℝ) : a * b ≤ (a ^ 2 + b ^ 2) / 2 := by nlinarith [sq_nonneg (a - b)]' >"$math/Math.lean"
  (
    cd "$math"
    "$zan" sync
    time "$zan" export nix
    "$zan" export nix --check
  )
  # Nix has its own copy of all that it needs.
  rm -rf "$math/.lake"
  build "$math"
  [ -e "$math-result/lib/lean/Math.olean" ] || fault "the build has no Math.olean"
  if grep -qE 'Built Mathlib' "$math.log"; then fault "the build compiled Mathlib"; fi
fi
echo "0 faults"
