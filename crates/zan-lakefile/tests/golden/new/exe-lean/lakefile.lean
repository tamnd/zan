import Lake
open Lake DSL

package "hello" where
  version := v!"0.1.0"

@[default_target]
lean_exe "hello" where
  root := `Main
