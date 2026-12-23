#!/bin/bash
# Make a project for `zan-dev replay-setup-file` (exit criterion 1.7) in DIR,
# build it, and write the `--file` and `--toolchain` options of the replay
# for it to DIR.options, one option on a line.
#
#   replay-project.sh CORPUS DIR
#
# CORPUS is one of:
#   mathlib    a project that requires Mathlib $LEAN, with the cache from
#              `zan cache get`, small files that import Mathlib modules, and
#              one file that imports all of Mathlib;
#   batteries  Batteries at the tag $BATTERIES, built with Lake;
#   multi      a small project of nine modules on Lean $LEAN, with a second
#              toolchain $SECOND for the toolchain changes of the replay. One
#              module does not compile, and one module imports it.
#
# `lake`, `lean` and `zan` must be the proxies of zan on PATH.
set -euo pipefail
corpus=$1 dir=$2
: "${LEAN:?}" "${BATTERIES:?}" "${SECOND:?}"

put() { # file, then the text on stdin
  mkdir -p "$(dirname "$1")"
  cat > "$1"
}

case "$corpus" in
mathlib)
  parent=$(dirname "$dir")
  (cd "$parent" && zan new "$(basename "$dir")" --mathlib="$LEAN")
  cd "$dir"
  # Since August 2026 this module of Mathlib only imports
  # Mathlib.Basic.Real.Basic, which does not bring `norm_num`.
  put Bench/Real.lean <<'EOF'
import Mathlib.Data.Real.Basic
example : (2 : ℝ) + 2 = 2 + 2 := rfl
EOF
  put Bench/Group.lean <<'EOF'
import Mathlib.Algebra.Group.Basic
example {G : Type} [Group G] (a : G) : a * a⁻¹ = 1 := mul_inv_cancel a
EOF
  put Bench/List.lean <<'EOF'
import Mathlib.Data.List.Basic
example : [1, 2].length = 2 := rfl
EOF
  put Bench/Order.lean <<'EOF'
import Mathlib.Order.Lattice
example {α : Type} [Lattice α] (a : α) : a ⊔ a = a := sup_idem a
EOF
  put Bench/Local.lean <<'EOF'
import Bench.Group
import Bench.Light.A
def Bench.local : Nat := Bench.Light.a
EOF
  put Bench/Light/A.lean <<'EOF'
def Bench.Light.a : Nat := 1
EOF
  put Bench/Light/B.lean <<'EOF'
import Bench.Light.A
import Bench.List
def Bench.Light.b : Nat := Bench.Light.a + 1
EOF
  put Bench/Light/C.lean <<'EOF'
import Bench.Light.B
import Lean
def Bench.Light.c : Nat := Bench.Light.b + 1
EOF
  put Bench/All.lean <<'EOF'
import Mathlib
example : (2 : ℕ) + 2 = 4 := rfl
EOF
  # Build the new modules by name: the root file of the library does not
  # import them.
  zan cache get
  files="Bench/Real.lean Bench/Group.lean Bench/List.lean Bench/Order.lean Bench/Local.lean Bench/Light/A.lean Bench/Light/B.lean Bench/Light/C.lean Bench/All.lean"
  modules=""
  for f in $files; do m=${f%.lean}; modules="$modules ${m//\//.}"; done
  # shellcheck disable=SC2086
  lake build $modules
  ;;
batteries)
  git clone -q --depth 1 --branch "$BATTERIES" https://github.com/leanprover-community/batteries "$dir"
  cd "$dir"
  lake build
  files="Batteries/Classes/Cast.lean Batteries/Data/Bool.lean Batteries/Data/List/Interleave.lean Batteries/Data/Stream.lean
    Batteries/Recycling/RBTree.lean Batteries/CodeAction/Deprecated.lean Batteries/Data/Fin/OfBits.lean
    Batteries/Data/Nat/Bitwise.lean Batteries/Lean/EStateM.lean Batteries/Lean/PersistentHashSet.lean
    Batteries/Tactic/Lint/Frontend.lean Batteries/Util/Pickle.lean Batteries/Data/BinomialHeap/Basic.lean
    Batteries/Data/String/AsciiCasing.lean Batteries/Tactic/HelpCmd.lean Batteries/Data/List/Scan.lean
    Batteries/Control/AlternativeMonad.lean"
  for f in $files; do [ -f "$f" ] || { echo "Batteries $BATTERIES has no $f"; exit 1; }; done
  ;;
multi)
  mkdir -p "$dir"
  cd "$dir"
  echo "leanprover/lean4:$LEAN" > lean-toolchain
  put lakefile.toml <<'EOF'
name = "multi"
version = "0.1.0"
defaultTargets = ["Multi"]

[[lean_lib]]
name = "Multi"
EOF
  put Multi.lean <<'EOF'
import Multi.Top
import Multi.Leaf
EOF
  put Multi/Basic.lean <<'EOF'
def Multi.one : Nat := 1
theorem Multi.one_pos : 0 < Multi.one := by decide
EOF
  put Multi/Broken.lean <<'EOF'
import Multi.Basic
def Multi.bad : Nat := "not a number"
EOF
  put Multi/Leaf.lean <<'EOF'
def Multi.leaf : String := "leaf"
EOF
  put Multi/List.lean <<'EOF'
import Multi.Basic
def Multi.ones (n : Nat) : List Nat := List.replicate n Multi.one
theorem Multi.ones_length (n : Nat) : (Multi.ones n).length = n := by simp [Multi.ones]
EOF
  put Multi/Meta.lean <<'EOF'
import Lean
open Lean Elab Command
elab "#multi" : command => logInfo "multi"
EOF
  put Multi/Sum.lean <<'EOF'
import Multi.List
import Multi.Meta
def Multi.sum (n : Nat) : Nat := (Multi.ones n).foldl (· + ·) 0
#multi
EOF
  put Multi/Top.lean <<'EOF'
import Multi.Sum
import Multi.List
theorem Multi.top : Multi.sum 0 = 0 := rfl
EOF
  put Multi/UsesBroken.lean <<'EOF'
import Multi.Broken
def Multi.useBad : Nat := Multi.bad + 1
EOF
  zan toolchain install "leanprover/lean4:$SECOND"
  lake build
  files="Multi.lean Multi/Basic.lean Multi/List.lean Multi/Meta.lean Multi/Sum.lean Multi/Broken.lean Multi/UsesBroken.lean Multi/Top.lean Multi/Leaf.lean"
  ;;
*)
  echo "unknown corpus $corpus"
  exit 1
  ;;
esac

cd "$dir"
{
  for f in $files; do printf -- '--file\n%s\n' "$f"; done
  if [ "$corpus" = multi ]; then printf -- '--toolchain\nleanprover/lean4:%s\n' "$SECOND"; fi
} > "$dir.options"
