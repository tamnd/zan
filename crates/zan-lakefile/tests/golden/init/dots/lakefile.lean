import Lake
open Lake DSL

package "foo-bar-baz" where
  version := v!"0.1.0"

@[default_target]
lean_lib «Foo».«Bar».«Baz» where
  -- add library configuration options here
