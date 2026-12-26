# Manifests from Reservoir packages

Each file is a `lake-manifest.json` from a package of the Reservoir index,
as it is in the repository at the commit below. The test `corpus_round_trip`
in `tests/write.rs` reads each file and writes it in the format of its own
`version`, and the bytes must not change. zan does not write the versions
before 1.2.0, so the test only reads those files.

| File | Version | Repository | Commit |
|---|---|---|---|
| `alma-n--game.json` | 7 | alma-n/ConstructiveLogicCourseGame | 2ca670da41a597ba4d7660717a6681ac4a2b06cf |
| `riccardobrasca--flt3.json` | 1.0.0 | riccardobrasca/flt3 | e7f8239dc11ee1734bdc597131d76fb780bcf3ba |
| `siddhartha-gadgil--leanaide.json` | 1.1.0 | siddhartha-gadgil/LeanAide | ec5cf73f20ac136d654cc563e8cc37fb4a298f62 |
| `etheorem--leanp2p.json` | 1.2.0 | etheorem/leanp2p | 5e0ab5ed2183c6a0b1429ead34fa3fcd1e5ca632 |
| `scidonia--leanin.json` | 1.3.0 | scidonia/leanin | 5b3506461a787b28b23e7356db11b8e7c6e02bc6 |
| `nethermindeth--foxglove.json` | 1.3.0 | NethermindEth/Foxglove | 6093a8e7219bdb3c92990e70fff7749093a7b9ba |
| `leanprover-community--mathlib.json` | 1.3.0 | leanprover-community/mathlib4 | 3b556f815b813d7d43e156c4ffc2c07abb413ce0 |

They cover a `subDir` (alma-n, etheorem, Foxglove), `inputRev: null`
(flt3), names in `«»` (LeanAide, leanin, Foxglove), path entries (LeanAide,
etheorem, leanin) and `fixedToolchain: true` (leanin, mathlib4).
