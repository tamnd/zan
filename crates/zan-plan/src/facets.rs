//! The facets that Lake declares itself.
//!
//! The `module_facet` command of a `lakefile.lean` cannot take the name of
//! a facet of Lake: Lean says that the name is already declared. But a
//! handwritten declaration can:
//!
//! ```lean
//! @[«module_facet»]
//! def oleanAgain : ModuleFacetDecl where
//!   name := `module.olean
//!   config := mkFacetJobConfig fun mod => return Job.pure mod.oleanFile
//! ```
//!
//! Lake keeps one map of the facets for the whole workspace, and a facet
//! of a lakefile replaces the facet of Lake with the same name. Then Lake
//! runs the facet of the lakefile for each module of each package, and not
//! only for the package that declares it. zan computes what the facets of
//! Lake do, so it cannot tell what Lake builds in such a workspace.

use serde_json::Value;
use zan_imports::Name;
use zan_probe::ProbeOutput;
use zan_trace::Epoch;

/// The names of the facets that Lake declares with `builtin_facet`, in
/// byte order, each with the first tested tag that declares it. No tested
/// tag removes a name that an earlier tag declares.
const BUILTIN: [(&str, &str); 69] = [
    ("extern_lib.default", "v4.32.0"),
    ("extern_lib.dynlib", "v4.32.0"),
    ("extern_lib.shared", "v4.32.0"),
    ("extern_lib.static", "v4.32.0"),
    ("input_dir.default", "v4.32.0"),
    ("input_file.default", "v4.32.0"),
    ("lean_exe.default", "v4.32.0"),
    ("lean_exe.exe", "v4.32.0"),
    ("lean_lib.default", "v4.32.0"),
    ("lean_lib.elabArts", "v4.36.0"),
    ("lean_lib.extraDep", "v4.32.0"),
    ("lean_lib.irArts", "v4.36.0"),
    ("lean_lib.leanArts", "v4.32.0"),
    ("lean_lib.modules", "v4.32.0"),
    ("lean_lib.shared", "v4.32.0"),
    ("lean_lib.static", "v4.32.0"),
    ("lean_lib.static.export", "v4.32.0"),
    ("module.bc", "v4.32.0"),
    ("module.bc.o", "v4.32.0"),
    ("module.c", "v4.32.0"),
    ("module.c.o", "v4.32.0"),
    ("module.c.o.export", "v4.32.0"),
    ("module.c.o.noexport", "v4.32.0"),
    ("module.depHash", "v4.33.0"),
    ("module.depTrace", "v4.33.0"),
    ("module.deps", "v4.32.0"),
    ("module.dynlib", "v4.32.0"),
    ("module.elabArts", "v4.36.0"),
    ("module.elabImportInfo", "v4.38.0-rc2"),
    ("module.exportInfo", "v4.32.0"),
    ("module.header", "v4.32.0"),
    ("module.ilean", "v4.32.0"),
    ("module.importAllArts", "v4.32.0"),
    ("module.importArts", "v4.32.0"),
    ("module.importInfo", "v4.32.0"),
    ("module.imports", "v4.32.0"),
    ("module.input", "v4.32.0"),
    ("module.ir", "v4.32.0"),
    ("module.ir.sig", "v4.33.0"),
    ("module.irArts", "v4.36.0"),
    ("module.irSigExportInfo", "v4.38.0-rc2"),
    ("module.lean", "v4.32.0"),
    ("module.leanArts", "v4.32.0"),
    ("module.linkInfoExport", "v4.33.0"),
    ("module.linkInfoNoExport", "v4.33.0"),
    ("module.ltar", "v4.32.0"),
    ("module.metaExportInfo", "v4.36.0"),
    ("module.o", "v4.32.0"),
    ("module.o.export", "v4.32.0"),
    ("module.o.noexport", "v4.32.0"),
    ("module.olean", "v4.32.0"),
    ("module.olean.private", "v4.32.0"),
    ("module.olean.server", "v4.32.0"),
    ("module.precompileImports", "v4.32.0"),
    ("module.presetup", "v4.33.0"),
    ("module.setup", "v4.32.0"),
    ("module.transImports", "v4.32.0"),
    ("package.artifactCache", "v4.37.0"),
    ("package.barrel", "v4.32.0"),
    ("package.cache", "v4.32.0"),
    ("package.defaultModules", "v4.35.0"),
    ("package.deps", "v4.32.0"),
    ("package.extraDep", "v4.32.0"),
    ("package.optArtifactCache", "v4.37.0"),
    ("package.optBarrel", "v4.32.0"),
    ("package.optCache", "v4.32.0"),
    ("package.optRelease", "v4.32.0"),
    ("package.release", "v4.32.0"),
    ("package.transDeps", "v4.32.0"),
];

/// Why the facets of the lakefile of the package `base` make the whole
/// workspace unknown with Lake `tag`, if they do: the probe output names a
/// facet with the name of a facet of Lake.
///
/// For a tag that zan does not know, the names of all tested tags count.
/// This can make a workspace unknown when it is not necessary, but it never
/// gives a wrong answer.
pub(crate) fn replaced(base: &Name, output: &ProbeOutput, tag: &str) -> Option<String> {
    let facets = output.json().get("facets").and_then(Value::as_array)?;
    let known = position(tag);
    let name = facets
        .iter()
        .filter_map(|f| f.get("name").and_then(Value::as_str))
        .find(|n| is_builtin(n, known))?;
    Some(if known.is_some() {
        format!(
            "the lakefile of `{base}` declares the facet `{name}`, which replaces the facet of Lake with this name in all packages"
        )
    } else {
        format!(
            "the lakefile of `{base}` declares the facet `{name}`. zan does not know the facets of Lake {tag}, and in the versions that zan knows, this facet replaces the facet of Lake with this name in all packages"
        )
    })
}

/// The position of `tag` in the tested tags.
fn position(tag: &str) -> Option<usize> {
    Epoch::tested_tags().position(|t| t == tag)
}

/// If Lake declares the facet `name` in the tested tag at position `known`,
/// or in a tested tag when `known` is `None`.
fn is_builtin(name: &str, known: Option<usize>) -> bool {
    let Ok(i) = BUILTIN.binary_search_by(|(n, _)| (*n).cmp(name)) else {
        return false;
    };
    known.is_none_or(|k| position(BUILTIN[i].1).is_some_and(|first| first <= k))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_names_are_in_byte_order() {
        assert!(BUILTIN.windows(2).all(|w| w[0].0 < w[1].0));
    }

    #[test]
    fn each_name_has_a_tested_tag() {
        for (name, first) in BUILTIN {
            assert!(position(first).is_some(), "{name}: {first}");
        }
    }

    #[test]
    fn a_name_counts_from_the_tag_that_declares_it() {
        let v4_32 = position("v4.32.0");
        let v4_33 = position("v4.33.0");
        assert!(is_builtin("module.olean", v4_32));
        assert!(!is_builtin("module.presetup", v4_32));
        assert!(is_builtin("module.presetup", v4_33));
        assert!(is_builtin("module.presetup", None));
        assert!(!is_builtin("module.mine", None));
    }

    #[test]
    fn the_text_says_if_zan_knows_the_tag() {
        let json = serde_json::json!({
            "schema": "zan-probe/1",
            "probe": {"epoch": 1, "lean_githash": "0"},
            "package": {"name": "dep"},
            "requires": [], "lean_libs": [], "lean_exes": [], "input_files": [],
            "input_dirs": [], "custom_targets": [], "scripts": [],
            "facets": [{"name": "module.presetup", "on": "module"}],
            "cache_services": [], "default_targets": [], "post_update_hooks": 0,
        });
        let output = ProbeOutput::parse(json.to_string().as_bytes(), 1, "0")
            .unwrap_or_else(|e| panic!("{e}"));
        let dep = Name::from_strs(["dep"]);
        assert_eq!(replaced(&dep, &output, "v4.32.0"), None);
        assert_eq!(
            replaced(&dep, &output, "v4.33.0").as_deref(),
            Some(
                "the lakefile of `dep` declares the facet `module.presetup`, which replaces the facet of Lake with this name in all packages"
            )
        );
        assert_eq!(
            replaced(&dep, &output, "v4.39.0").as_deref(),
            Some(
                "the lakefile of `dep` declares the facet `module.presetup`. zan does not know the facets of Lake v4.39.0, and in the versions that zan knows, this facet replaces the facet of Lake with this name in all packages"
            )
        );
    }
}
