import Lake
open Lake DSL

package foo where
  version := v!"0.1.0"
  leanOptions := #[⟨`autoImplicit, false⟩]

require "leanprover-community" / batteries @ git "main"
require bar from git "https://example.com/bar" @ "v1" / "sub"
require baz from "../baz" with NameMap.empty.insert `x "y"
require qux @ git (get_config? qrev |>.getD "main") from git "https://example.com/qux"

@[default_target]
lean_lib Foo where
  roots := #[`Foo]

lean_exe foo where
  root := `Main

/-- say hi -/
script hi do
  return 0

target t : Unit := return Job.pure ()
