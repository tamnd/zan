import Lake
open Lake DSL

package lfile where
  moreLeanArgs := #["-DmaxHeartbeats=300000"]
  leanOptions := #[⟨`autoImplicit, false⟩, ⟨`pp.all, true⟩]
  extraDepTargets := #[`pkgstamp]

target stamp pkg : System.FilePath :=
  inputTextFile (pkg.dir / "stamp.txt")

target pkgstamp pkg : System.FilePath :=
  inputTextFile (pkg.dir / "pkgstamp.txt")

lean_lib Lf where
  extraDepTargets := #[`stamp]

lean_lib Lg
