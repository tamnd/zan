import Util.A
import Dep

def main (args : List String) : IO UInt32 := do
  IO.println s!"interp {a + dep + args.length}"
  return 0
