/-
Copyright (c) 2026 zan contributors.
Released under Apache 2.0 license as described in the file LICENSE.
-/
import Lake
import Lake.CLI.Translate.Toml
import Lake.Load.Lean.Eval
import Lake.Load.Manifest
import Lake.Load.Package
import Lean.Elab.Frontend
import Lean.Elab.Import

/-! # zan-probe, epoch 1

For Lake from v4.32.0 to v4.35.0-rc2. A path dependency has no `copy` flag,
and a lakefile cannot declare cache services.

zan puts `Probe.lean` after this file.
-/

open Lean Lake System

namespace ZanProbe

/-- The probe epoch of this source. -/
def epoch : Nat := 1

/-- The JSON of a dependency source. -/
def srcJson : Option DependencySrc → Json
  | none => .null
  | some (.path dir) =>
    Json.mkObj [("type", "path"), ("dir", dir.toString), ("copy", false)]
  | some (.git url rev subDir) =>
    Json.mkObj [("type", "git"), ("url", url),
      ("rev", toJson rev), ("subDir", toJson (subDir.map (·.toString)))]

/-- The names of the cache services of the package. This Lake has none. -/
def cacheServiceNames (_ : Package) : Array Json := #[]

end ZanProbe
