import Lake.Load.Manifest
open Lake Lean System

def showOpt (o : Option String) : String := o.getD "<none>"

def showName (n : Name) : String :=
  let rec parts : Name → List String
    | .anonymous => []
    | .str p s => parts p ++ ["s:" ++ s]
    | .num p k => parts p ++ ["n:" ++ toString k]
  "[" ++ ", ".intercalate (parts n) ++ "] " ++ toString n

def showEntry (e : PackageEntry) : String :=
  let base := s!"package name={showName e.name} scope={e.scope} inherited={e.inherited} configFile={e.configFile} manifestFile={showOpt (e.manifestFile?.map toString)}"
  match e.src with
  | .path dir copy => base ++ s!" type=path dir={dir} copy={copy}"
  | .git url rev inputRev? subDir? => base ++ s!" type=git url={url} rev={rev} inputRev={showOpt inputRev?} subDir={showOpt (subDir?.map toString)}"

def main (args : List String) : IO Unit := do
  for file in args do
    IO.println s!"file {file}"
    let contents ← IO.FS.readFile file
    match Manifest.parse contents with
    | .error e => IO.println s!"error {e}"
    | .ok m =>
      IO.println s!"name {showName m.name}"
      IO.println s!"lakeDir {m.lakeDir}"
      IO.println s!"packagesDir {showOpt (m.packagesDir?.map toString)}"
      IO.println s!"fixedToolchain {m.fixedToolchain}"
      for e in m.packages do IO.println (showEntry e)
