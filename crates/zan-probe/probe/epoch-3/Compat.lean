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

/-! # zan-probe, epoch 3

For Lake from v4.37.0-rc1. A path dependency has a `copy` flag, and a
lakefile can declare cache services.

zan puts `Probe.lean` after this file.
-/

open Lean Lake System

namespace ZanProbe

/-- The probe epoch of this source. -/
def epoch : Nat := 3

/-- The JSON of a dependency source. -/
def srcJson : Option DependencySrc → Json
  | none => .null
  | some (.path dir copy) =>
    Json.mkObj [("type", "path"), ("dir", dir.toString), ("copy", copy)]
  | some (.git url rev subDir) =>
    Json.mkObj [("type", "git"), ("url", url),
      ("rev", toJson rev), ("subDir", toJson (subDir.map (·.toString)))]

/-- The names of the cache services of the package, without escapes.
`cache_service «mathlib-lakecache»` gives `mathlib-lakecache`, as Lake writes
it in `lakefile.toml`: the DSL makes the name from one string. -/
def cacheServiceNames (pkg : Package) : Array Json :=
  pkg.cacheServices.toList.toArray.map fun (n, _) => Json.str (n.toString (escape := false))

end ZanProbe
