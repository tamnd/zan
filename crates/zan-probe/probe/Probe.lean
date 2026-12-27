/-
Copyright (c) 2026 zan contributors.
Released under Apache 2.0 license as described in the file LICENSE.
-/

/-! # zan-probe

The probe loads one `lakefile.lean` with the toolchain's own Lake library and
writes the configuration as `zan-probe/1` JSON to the file `--out`.

zan builds the probe from two files: `epoch-N/Compat.lean` first, then this
file. The epoch file has the imports and the few definitions that differ
between Lake releases: `epoch`, `srcJson` and `cacheServiceNames`. This file
has the rest, and every epoch shares it.

The JSON does not go to standard output, because the lakefile is a program
too and can write there. The probe makes the `--out` file empty before it
does anything else. zan reads a missing file as "the probe did not start",
for example because the loader did not find the Lean libraries.

`LakefileConfig.loadFromEnv`, `mkPackage` and `Package.mkTomlConfig` are
public in each supported Lake. Lake's `elabConfigFile` is private, so the
probe elaborates the file itself, in the same steps.

The probe writes only the `--out` file. Lake writes `.lake/config/<idx>/lakefile.olean`
and its trace; the probe does not, because zan caches the JSON instead.

Usage:

```
zan-probe --out <file> --sysroot <toolchain> --ws <dir> [--rel-dir <dir>]
          [--file <file>] [--idx <n>] [--name <name>] [-K key=value]...
```
-/

open Lean Lake System

namespace ZanProbe

/-- The output schema. zan rejects output with another value. -/
def schema : String := "zan-probe/1"

/-- The command line of the probe. -/
structure Args where
  out : Option FilePath := none
  sysroot : Option FilePath := none
  ws : FilePath := "."
  relDir : FilePath := "."
  file : FilePath := defaultLeanConfigFile
  idx : Nat := 0
  name : Name := .anonymous
  opts : NameMap String := {}

/-- Split a `-K` argument as Lake does: the key is up to the first `=`. -/
def parseKeyValue (kv : String) : Name × String :=
  match kv.splitOn "=" with
  | [] => (Name.anonymous, "")
  | [key] => (key.toName, "")
  | key :: rest => (key.toName, "=".intercalate rest)

/-- Read the command line. -/
partial def parseArgs (args : List String) (acc : Args := {}) : Except String Args :=
  match args with
  | [] => .ok acc
  | "--out" :: v :: rest => parseArgs rest {acc with out := some v}
  | "--sysroot" :: v :: rest => parseArgs rest {acc with sysroot := some v}
  | "--ws" :: v :: rest => parseArgs rest {acc with ws := v}
  | "--rel-dir" :: v :: rest => parseArgs rest {acc with relDir := v}
  | "--file" :: v :: rest => parseArgs rest {acc with file := v}
  | "--idx" :: v :: rest =>
    match v.toNat? with
    | some n => parseArgs rest {acc with idx := n}
    | none => .error s!"--idx needs a number, not '{v}'"
  | "--name" :: v :: rest => parseArgs rest {acc with name := v.toName}
  | "-K" :: v :: rest =>
    let (k, val) := parseKeyValue v
    parseArgs rest {acc with opts := acc.opts.insert k val}
  | arg :: _ => .error s!"unknown argument '{arg}'"

/--
A name as Lake writes it in TOML and in `lake-manifest.json`. A part that is
not an identifier gets `«` and `»`, so `«Http.lean»` (one part) and
`Http.lean` (two parts) stay apart.
-/
def nameStr (n : Name) : String := n.toString

/-- A TOML key or an option name, as it is, for example `pp.unicode.fun`. -/
def keyStr (n : Name) : String := n.toString (escape := false)

/-! ## TOML to JSON -/

mutual

/-- Convert a TOML value from Lake's encoder to JSON. -/
partial def tomlToJson : Toml.Value → Json
  | .string _ s => .str s
  | .integer _ n => .num (JsonNumber.fromInt n)
  | .float _ f =>
    match JsonNumber.fromFloat? f with
    | .inr n => .num n
    | .inl s => .str s
  | .boolean _ b => .bool b
  | .dateTime _ dt => .str (toString dt)
  | .array _ xs => .arr (xs.map tomlToJson)
  | .table' _ t => tableToJson t

/-- Convert a TOML table to a JSON object. The key order is kept. -/
partial def tableToJson (t : Toml.Table) : Json :=
  Json.mkObj <| t.items.toList.map fun (k, v) => (keyStr k, tomlToJson v)

end

/-- The array in key `k` of a table, as JSON values. -/
def tableArray (t : Toml.Table) (k : Name) : Array Json :=
  match t.find? k with
  | some (.array _ xs) => xs.map tomlToJson
  | _ => #[]

/-! ## `require` syntax -/

/-- The kinds of syntax a static `require` term can contain. -/
def isLiteralKind (k : SyntaxNodeKind) : Bool :=
  k == strLitKind || k == numLitKind || k == scientificLitKind ||
  k == nameLitKind || k == charLitKind

/--
A term is static when it is made of literals and `get_config?` only.
Identifiers can name any definition, which can run IO, so they make a term
not static. The one exception is the option name in `get_config? name`.
-/
partial def isStaticTerm (stx : Syntax) : Bool :=
  match stx with
  | .missing => true
  | .atom .. => true
  | .ident .. => false
  | .node _ k args =>
    if k == `Lake.DSL.getConfig || isLiteralKind k then
      true
    -- `get_config? x |>.getD "v"` and `(get_config? x).getD "v"` give a default.
    else if k == ``Parser.Term.pipeProj && args.size == 4 && isGetD args[2]! then
      isStaticTerm args[0]! && isStaticTerm args[3]!
    else if k == ``Parser.Term.proj && args.size == 3 && isGetD args[2]! then
      isStaticTerm args[0]!
    else
      args.all isStaticTerm
where
  isGetD (field : Syntax) : Bool := field.isIdent && field.getId == `getD

/-- The syntax of one `require` command. -/
structure RequireSyntax where
  name : Name
  static : Bool
  line : Nat
  col : Nat

/-- Find the name, the position and the static flag of a `require` command. -/
def requireSyntax? (fileMap : FileMap) (cmd : Syntax) : Option RequireSyntax := do
  guard (cmd.getKind == `Lake.DSL.requireDecl)
  -- `requireDecl` is `docComment? "require" depSpec`.
  let spec := cmd[2]
  -- `depSpec` is `depName (" @ " verSpec)? (" from " fromSource)? (" with " term)?`.
  let depName := spec[0]
  -- `depName` is `(str " / ")? identOrStr`.
  -- `identOrStr` is `ident <|> str`.
  let nameStx := depName[1][0]
  let name := match nameStx.isStrLit? with
    | some s => Name.mkSimple s
    | none => nameStx.getId
  let terms := #[spec[1], spec[2], spec[3]]
  let static := terms.all isStaticTerm
  let pos := fileMap.toPosition (cmd.getPos?.getD 0)
  return {name, static, line := pos.line, col := pos.column}

/-! ## Output -/

/-- The JSON of a dependency version. -/
def versionJson : InputVer → Json
  | .none => .null
  | .git rev => Json.mkObj [("kind", "git"), ("rev", rev)]
  | .ver ver => Json.mkObj [("kind", "ver"), ("range", ver.toString)]

/-- The JSON of one `require`. -/
def requireJson (dep : Dependency) (stx? : Option RequireSyntax) : Json :=
  let opts := Json.mkObj <| dep.opts.toList.map fun (k, v) => (keyStr k, Json.str v)
  let (static, pos) := match stx? with
    | some s => (s.static, Json.mkObj [("line", s.line), ("col", s.col)])
    | none => (false, Json.null)
  Json.mkObj [
    ("name", nameStr dep.name),
    ("scope", dep.scope),
    ("version", versionJson dep.version),
    ("src", srcJson dep.src?),
    ("options", opts),
    ("static", static),
    ("pos", pos)]

/-- The target kinds that Lake can write to TOML. -/
def declarativeKinds : Array Name :=
  #[LeanLib.configKind, LeanExe.configKind, InputFile.configKind, InputDir.configKind]

/-- The top-level keys that `mkTomlConfig` adds after the package fields. -/
def nonPackageKeys : Array Name :=
  #[`defaultTargets, `require, `cache_service, LeanLib.keyword, LeanExe.keyword,
    InputFile.keyword, InputDir.keyword]

/--
Lake's format constants, as 14.11 compares them with zan's table.
`BuildMetadata.schemaVersion` is private to its module, so the probe cannot
read the trace schema. It gives `null`, and zan uses its own table.
-/
def lakeConstants : Json :=
  Json.mkObj [
    ("lake_version", Lake.versionString),
    ("trace_schema", Json.null),
    ("manifest_version", toString Manifest.version),
    ("hash", "murmur64"),
    ("cache_map_schema", toString CacheMap.schemaVersion),
    ("cache_output_schema", CacheOutput.schemaVersion)]

/-- The components of a path, without empty and `.` components. -/
def pathParts (p : FilePath) : List String :=
  p.components.filter fun c => c != "" && c != "."

/--
`true` if `p` is `dir` or lies in `dir`. This compares whole components, so
`lib/lean-x` does not lie in `lib/lean`.
-/
def isUnder (dir p : FilePath) : Bool :=
  let d := pathParts dir
  p.isAbsolute == dir.isAbsolute && d.isPrefixOf (pathParts p)

/--
Each loaded module whose `.olean` lies outside the toolchain. This is every
module of the environment, not only the direct imports: if the lakefile
imports `A` and `A` imports `B`, a new `B` can leave `A.olean` as it was.
-/
def localImports (sysroot : FilePath) (env : Environment) : IO (Array Json) := do
  let libDir := sysroot / "lib" / "lean"
  let mut out := #[]
  for m in env.allImportedModuleNames do
    let olean ← try findOLean m catch _ => pure ""
    if !isUnder libDir olean then
      out := out.push <| Json.mkObj [("module", nameStr m), ("olean", olean.toString)]
  return out

/-- Print the messages of the elaborator on standard error. -/
def printMessages (log : MessageLog) : IO Unit := do
  for msg in log.toList do
    IO.eprint (← msg.toString (includeEndPos := true))

/-- What the probe learns from a configuration file besides Lake's model. -/
structure Loaded where
  fileCfg : LakefileConfig
  requires : Array RequireSyntax := #[]
  imports : Array Json := #[]

/-- Elaborate a `lakefile.lean` as Lake's `elabConfigFile` does, then load it. -/
unsafe def loadLean (args : Args) (sysroot pkgDir configFile : FilePath) :
    IO (Option Loaded) := do
  let input ← IO.FS.readFile configFile
  let inputCtx := Parser.mkInputContext input configFile.toString
  let (header, parserState, messages) ← Parser.parseHeader inputCtx
  let imports := Elab.headerToImports header
  enableInitializersExecution
  let env ← importModules (loadExts := true) imports {} 1024
  let env := env.setMainModule `lakefile
  let env := nameExt.setState env ⟨args.idx, args.name⟩
  let env := dirExt.setState env pkgDir
  let env := optsExt.setState env args.opts
  let commandState := Elab.Command.mkState env messages {}
  let s ← Elab.IO.processCommands inputCtx parserState commandState
  printMessages s.commandState.messages
  if s.commandState.messages.hasErrors then
    IO.eprintln s!"{configFile}: package configuration has errors"
    return none
  let some fileCfg ← (LakefileConfig.loadFromEnv s.commandState.env {}).toBaseIO
    | return none
  let requires := s.commands.filterMap (requireSyntax? inputCtx.fileMap)
  let imports ← localImports sysroot env
  return some {fileCfg, requires, imports}

/-- Load the configuration file and write the JSON. -/
unsafe def run (args : Args) : IO UInt32 := do
  let sysroot ← match args.sysroot with
    | some s => pure s
    | none => findSysroot
  initSearchPath sysroot
  let some ws ← resolvePath? args.ws
    | throw <| IO.userError s!"workspace directory not found: {args.ws}"
  let pkgDir := ws / args.relDir
  let some configFile ← resolvePath? (pkgDir / args.file)
    | throw <| IO.userError s!"configuration file not found: {pkgDir / args.file}"
  let isToml := args.file.extension == some "toml"
  let loadCfg : LoadConfig := {
    lakeEnv := default, wsDir := ws, pkgIdx := args.idx, pkgName := args.name,
    relPkgDir := args.relDir, pkgDir, relConfigFile := args.file, configFile,
    configLang? := some (if isToml then .toml else .lean), lakeOpts := args.opts }
  let loaded? ← if isToml then
      pure <| (fun fileCfg => {fileCfg}) <$> (← (loadTomlConfig loadCfg).toBaseIO)
    else
      loadLean args sysroot pkgDir configFile
  let some {fileCfg, requires, imports} := loaded?
    | return 1
  let pkg := mkPackage loadCfg fileCfg

  -- Lake's own TOML encoder gives each declarative field with Lake's names.
  -- It leaves out fields that have their default value, as Lake's
  -- `translate-config` does.
  let table := pkg.mkTomlConfig
  let package := tableToJson <| table.items.foldl (init := Toml.Table.empty)
    fun t (k, v) => if nonPackageKeys.contains k then t else t.insert k v

  -- A `require` in TOML is always static and has no position.
  let requires := pkg.depConfigs.map fun dep =>
    if isToml then requireJson dep (some {name := dep.name, static := true, line := 0, col := 0})
      |>.setObjVal! "pos" .null
    else requireJson dep (requires.find? (·.name == dep.name))

  let customTargets := pkg.targetDecls.filterMap fun decl =>
    if declarativeKinds.contains decl.kind then none
    else
      -- A `target` declaration has no kind of its own.
      let kind := if decl.kind.isAnonymous then "target" else nameStr decl.kind
      some <| Json.mkObj [("name", nameStr decl.name), ("kind", kind)]
  let facets := fileCfg.facetDecls.map fun decl =>
    Json.mkObj [("name", nameStr decl.name), ("on", nameStr decl.config.kind)]
  let native (lib : LeanLib) (linkObjs linkLibs : Nat) (more : List (String × Json)) : Json :=
    let names (shouldExport : Bool) :=
      toJson <| (lib.nativeFacets shouldExport).map (nameStr ·.name)
    let fields : List (String × Json) := [
      ("name", nameStr lib.name),
      ("backend", lib.backend.toString),
      ("leanc_args", toJson lib.leancArgs),
      ("weak_leanc_args", toJson lib.weakLeancArgs),
      ("link_objs", linkObjs),
      ("link_libs", linkLibs),
      ("facets", names false),
      ("facets_export", names true)]
    Json.mkObj (fields ++ more)
  let libNatives := pkg.leanLibs.map fun lib =>
    native lib lib.moreLinkObjs.size lib.moreLinkLibs.size [("lib_name", lib.libName)]
  let exeNatives := pkg.leanExes.map fun exe =>
    native exe.toLeanLib exe.moreLinkObjs.size exe.moreLinkLibs.size [
      ("file_name", exe.fileName.toString),
      ("interpreter", exe.supportInterpreter),
      ("link_args", toJson (pkg.moreLinkArgs ++ exe.config.moreLinkArgs)),
      ("weak_link_args", toJson (pkg.weakLinkArgs ++ exe.config.weakLinkArgs))]
  let scripts := pkg.scripts.toList.toArray.map fun (n, script) =>
    Json.mkObj [("name", nameStr n), ("doc", toJson script.doc?)]

  let out := Json.mkObj [
    ("schema", schema),
    ("probe", Json.mkObj [
      ("epoch", epoch),
      ("lean_githash", Lean.githash),
      ("platform", System.Platform.target)]),
    ("package", package),
    ("requires", Json.arr requires),
    ("lean_libs", Json.arr (tableArray table LeanLib.keyword)),
    -- What Lake computes for the object files and the links. `nativeFacets`
    -- is a function, so the TOML encoder leaves it out.
    ("lib_natives", Json.arr libNatives),
    ("lean_exes", Json.arr (tableArray table LeanExe.keyword)),
    ("exe_natives", Json.arr exeNatives),
    ("input_files", Json.arr (tableArray table InputFile.keyword)),
    ("input_dirs", Json.arr (tableArray table InputDir.keyword)),
    ("custom_targets", Json.arr customTargets),
    ("facets", Json.arr facets),
    ("scripts", Json.arr scripts),
    ("cache_services", Json.arr (cacheServiceNames pkg)),
    ("post_update_hooks", pkg.postUpdateHooks.size),
    ("default_targets", toJson (pkg.defaultTargets.map nameStr)),
    ("inputs", Json.mkObj [
      ("lakefile", args.file.toString),
      ("imports", Json.arr imports),
      ("options", Json.mkObj <| args.opts.toList.map fun (k, v) => (keyStr k, Json.str v))]),
    ("lake_constants", lakeConstants)]
  match args.out with
  | some file => IO.FS.writeFile file out.compress
  | none => IO.println out.compress
  return 0

end ZanProbe

unsafe def main (argv : List String) : IO UInt32 := do
  match ZanProbe.parseArgs argv with
  | .error e =>
    IO.eprintln s!"zan-probe: {e}"
    return 2
  | .ok args =>
    -- An empty `--out` file tells zan that the probe started.
    if let some file := args.out then
      try IO.FS.writeFile file ""
      catch e =>
        IO.eprintln s!"zan-probe: {e}"
        return 2
    try ZanProbe.run args
    catch e =>
      IO.eprintln s!"zan-probe: {e}"
      return 1
