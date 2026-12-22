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

/-! # zan-probe, epoch 2

For Lake from v4.35.0-rc3 to v4.36. A path dependency has a `copy` flag,
but a lakefile cannot declare cache services.

zan puts `Probe.lean` after this file.
-/

open Lean Lake System

namespace ZanProbe

/-- The probe epoch of this source. -/
def epoch : Nat := 2

/-- The JSON of a dependency source. -/
def srcJson : Option DependencySrc → Json
  | none => .null
  | some (.path dir copy) =>
    Json.mkObj [("type", "path"), ("dir", dir.toString), ("copy", copy)]
  | some (.git url rev subDir) =>
    Json.mkObj [("type", "git"), ("url", url),
      ("rev", toJson rev), ("subDir", toJson (subDir.map (·.toString)))]

/-- The names of the cache services of the package. This Lake has none. -/
def cacheServiceNames (_ : Package) : Array Json := #[]

end ZanProbe
