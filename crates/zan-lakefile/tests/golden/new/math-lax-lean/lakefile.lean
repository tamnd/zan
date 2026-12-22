import Lake
open Lake DSL

package "hello" where
  version := v!"0.1.0"
  keywords := #["math"]
  leanOptions := #[
    ⟨`pp.unicode.fun, true⟩ -- pretty-prints `fun a ↦ b`
  ]

require "leanprover-community" / "mathlib" @ git "v4.36.0"

@[default_target]
lean_lib «Hello» where
  -- add any library configuration options here
