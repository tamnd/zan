/-
Copyright (c) 2026 The taocp authors. All rights reserved.
Released under the Apache 2.0 licence as described in the file LICENSE.
-/
import Mathlib.Init

/-!
# The root of the package

The package `TAOCP` states and proves the items of *The Art of Computer Programming* by Donald E. Knuth: the definitions, the theorems, the algorithms, the programs and the exercises of Volumes 1 to 4B. Each item has a node in the map of tamnd/taocp, and the node names the Lean declaration.

This file holds the version of the package. The vocabulary is in `TAOCP/Notation/`, the algorithm model in `TAOCP/Algorithm/`, and the exercises in `TAOCP/Problems/`.
-/

namespace TAOCP

/-- The version of the package. The release script of tamnd/taocp sets it. -/
def version : String := "0.0.0"

end TAOCP
