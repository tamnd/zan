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
#              module does not compile, and one module imports it;
#   sweep-NAME a project for `--sweep`, at the commit that `pin` gives for
#              NAME and $LEAN, with all its files and no `--file` option.
#              The script sets the toolchain of the project to $LEAN, also
#              where the project has an other one at that commit: the
#              toolchain that answers is the one that counts. Mathlib and
#              the projects that require it get the Mathlib cache. The
#              script builds the other projects, but a failed build does not
#              stop it: the replay compares the answers for the files that do
#              not build too.
#
# `lake`, `lean` and `zan` must be the proxies of zan on PATH.
set -euo pipefail
corpus=$1 dir=$2
: "${LEAN:?}" "${BATTERIES:?}" "${SECOND:?}"

put() { # file, then the text on stdin
  mkdir -p "$(dirname "$1")"
  cat > "$1"
}

# The repository and the commit of the sweep project $1 for Lean $LEAN.
pin() {
  case "$1:$LEAN" in
  mathlib:v4.37.1) echo leanprover-community/mathlib4 58f6e1abecd1dd1ec62c854c5c1d0aa266502bcf ;;
  mathlib:v4.36.0) echo leanprover-community/mathlib4 fc4f59e577feb1a4956671bc04ac18aaaf8cd842 ;;
  batteries:v4.37.1) echo leanprover-community/batteries 18769424d1fbdc9c879be31a1c59d2f3aa5622b1 ;;
  batteries:v4.36.0) echo leanprover-community/batteries b4b25a3886a16daacaf6615c2eea7170a6e8f458 ;;
  aesop:v4.37.1) echo leanprover-community/aesop ca855b22e68cfea2e5c1c10cc7df40ed293e1cc2 ;;
  aesop:v4.36.0) echo leanprover-community/aesop 66ff77cf0c4c898799e4b94d14db55f7a02d0c5a ;;
  proofwidgets:v4.37.1) echo leanprover-community/ProofWidgets4 b73b2425e20b658d63cd5ae2ed30be6348834470 ;;
  proofwidgets:v4.36.0) echo leanprover-community/ProofWidgets4 2f0f3520daeac2d9310ff25b7a877a0e5cdaa203 ;;
  auto:v4.37.1) echo leanprover-community/lean-auto 5243d4b87ca694e93b5d9732abc00df0c6d8fe62 ;;
  auto:v4.36.0) echo leanprover-community/lean-auto 1b07c5c089785e5811165f2c67d11ec3ffb3e58c ;;
  physlib:v4.37.1) echo leanprover-community/physlib 133f3179ec166fad4959262a84d8c226fcb81d75 ;;
  physlib:v4.36.0) echo leanprover-community/physlib 03270954a7a16e80d0dbfba187a356c941bddad2 ;;
  noperthedron:v4.37.1) echo jcreedcmu/Noperthedron 8de0a8066cfb07024a955184c1558d2c3eb0e1db ;;
  noperthedron:v4.36.0) echo jcreedcmu/Noperthedron e5fd740d0c99387479edf9df0ba8fc92d0bf3c44 ;;
  docgen:v4.37.1) echo leanprover/doc-gen4 86f2462bb9e6c2033861adecd18314e8e7ecd485 ;;
  docgen:v4.36.0) echo leanprover/doc-gen4 b3ed25bf7905565f793c47f2a13737d742d96f14 ;;
  analysis:v4.36.0) echo teorth/analysis 554b68e71ada4b4af7d48e860179a67400fc4ec7 ;;
  # Plain Lake projects at the commits that Mathlib of the same release
  # requires.
  qq:v4.37.1) echo leanprover-community/quote4 18f91fdfbd847b5caa9f53cab0431d61a070bb7e ;;
  qq:v4.36.0) echo leanprover-community/quote4 ff055a2fcc835935e0ae607339b455a5f5896b4b ;;
  plausible:v4.37.1) echo leanprover-community/plausible a8bf4891aaf66ddc65658bd750547a9bf92d24e9 ;;
  plausible:v4.36.0) echo leanprover-community/plausible 054b228ce0ac61d767c6e71ba73a24728f191b72 ;;
  importgraph:v4.37.1) echo leanprover-community/import-graph f0ec96a5dd1e6b3bc30b24b8d4a8654f44400fb4 ;;
  importgraph:v4.36.0) echo leanprover-community/import-graph 8370c640afcd1cc3fb1cb9bf1560cc66eafee5e0 ;;
  esac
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
sweep-*)
  name=${corpus#sweep-}
  read -r repo commit <<< "$(pin "$name")"
  [ -n "${commit:-}" ] || { echo "no commit of $name for Lean $LEAN"; exit 1; }
  mkdir -p "$dir"
  cd "$dir"
  git init -q
  git fetch -q --depth 1 "https://github.com/$repo" "$commit"
  git checkout -q FETCH_HEAD
  echo "$repo $commit, toolchain $(cat lean-toolchain) at this commit, set to leanprover/lean4:$LEAN"
  echo "leanprover/lean4:$LEAN" > lean-toolchain
  # Lake gets the dependencies of the manifest when it loads the workspace.
  lake env true
  case "$name" in
  mathlib | physlib | noperthedron | analysis) zan cache get ;;
  esac
  case "$name" in
  mathlib | physlib) ;;
  *) lake build || echo "the build of $name failed" ;;
  esac
  files=""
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
