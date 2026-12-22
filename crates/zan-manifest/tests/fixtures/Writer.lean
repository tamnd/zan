/-
Read each manifest with Lake and write it again with `Manifest.save`, to
compare with `zan-dev manifest-corpus --as VERSION --expect OUT`.

  lean --run Writer.lean IN OUT LIST

LIST has one path on each line, relative to IN. The program writes the
manifest that Lake saves to OUT/PATH, or the error of Lake to
OUT/PATH.error. VERSION is the version that the Lake of this Lean writes.
-/
import Lake.Load.Manifest
open Lake Lean System

def writeOne (inRoot outRoot : FilePath) (rel : String) : IO Unit := do
  let out := outRoot / rel
  if let some dir := out.parent then IO.FS.createDirAll dir
  try
    let contents ← IO.FS.readFile (inRoot / rel)
    match Manifest.parse contents with
    | .ok m => m.save out
    | .error e => IO.FS.writeFile (out.toString ++ ".error") (e ++ "\n")
  catch e =>
    IO.FS.writeFile (out.toString ++ ".error") (toString e ++ "\n")

def main (args : List String) : IO UInt32 := do
  let [inRoot, outRoot, list] := args
    | IO.eprintln "usage: lean --run Writer.lean IN OUT LIST"; return 2
  for rel in (← IO.FS.lines list) do
    if !rel.isEmpty then writeOne inRoot outRoot rel
  return 0
