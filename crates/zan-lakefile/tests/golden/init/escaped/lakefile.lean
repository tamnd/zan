import Lake
open Lake DSL

package "a b" where
  version := v!"0.1.0"

lean_lib «A b» where
  -- add library configuration options here

@[default_target]
lean_exe "a b" where
  root := `Main
