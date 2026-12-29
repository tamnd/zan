//! What zan gets before it plans a build: the toolchain, the packages of
//! `lake-manifest.json` and the build files of Mathlib (spec 10.1).
//!
//! After a fresh `git clone`, a project has none of these. zan cannot plan
//! the build then, so the gate cannot check it, and Lake would clone
//! Mathlib and compile all of it. So zan gets them first, as `zan sync`
//! does. It uses the manifest as it is, and does not write it.
//!
//! Packages that are in place stay as they are here. If Mathlib is in
//! place and its build files are not, the gate stops the build. With
//! `--frozen`, zan gets no package.

use std::fs;
use std::path::Path;

use zan_cli::args::{CacheGetArgs, GlobalArgs};
use zan_errors::{Code, Diagnostic};
use zan_manifest::{DEFAULT_MANIFEST_FILE, Source};

use crate::Output;
use crate::gate::Allow;

/// The name of the package with a cache of build files.
const MATHLIB: &str = "mathlib";

/// The Git packages of the manifest that are not on disk.
#[derive(Debug, PartialEq, Eq)]
enum Missing {
    /// None that zan knows of.
    Nothing,
    /// This package and perhaps others, but the build files of Mathlib do
    /// not depend on it.
    Package(String),
    /// Mathlib, or a package that Mathlib itself needs in its own
    /// repository.
    Mathlib,
}

/// Get what the build of the project in `root` needs. `allow` has the
/// packages that Lake can compile: if Mathlib is one, zan gets no build
/// files for it.
pub(crate) fn before_build(
    root: &Path,
    allow: &Allow,
    global: &GlobalArgs,
    out: &Output,
) -> Result<(), Diagnostic> {
    crate::shared::refresh(root, out)?;
    match missing(root, global) {
        Missing::Nothing => {}
        Missing::Mathlib if !allow.has(MATHLIB) => get_mathlib(root, global, out)?,
        missing => clone(root, &missing, global, out)?,
    }
    crate::proxy::install_active(global)
}

/// As [`before_build`] for the `lake` proxy, which has the toolchain. It
/// does something only if Mathlib is not there: Lake does all else.
pub(crate) fn before_lake(
    root: &Path,
    global: &GlobalArgs,
    out: &Output,
) -> Result<(), Diagnostic> {
    if missing(root, global) != Missing::Mathlib {
        return Ok(());
    }
    // Lake says so if this directory has no lakefile.
    if zan_workspace::find_root(root, Some(root)).is_err() {
        return Ok(());
    }
    // The gate gives a warning for a bad file later.
    if Allow::load(None, root).is_ok_and(|allow| allow.has(MATHLIB)) {
        return Ok(());
    }
    get_mathlib(root, global, out)
}

/// As [`before_build`] for `zan check`. To get Mathlib, zan sometimes runs
/// a lakefile, and for this command only the sandbox of Lake can do that.
/// So it is an error if Mathlib is not there.
pub(crate) fn before_check(
    root: &Path,
    allow: &Allow,
    global: &GlobalArgs,
    out: &Output,
) -> Result<(), Diagnostic> {
    crate::shared::refresh(root, out)?;
    if missing(root, global) == Missing::Mathlib && !allow.has(MATHLIB) {
        return Err(Diagnostic::new(
            Code::RefuseBuild,
            "Mathlib is not downloaded yet, so `lake check` would compile all of it",
        )
        .hint("Run `zan sync` to get Mathlib and its build files")
        .hint(COMPILE));
    }
    crate::proxy::install_active(global)
}

/// The way to build without the cache.
const COMPILE: &str = "Set ZAN_ALLOW_BUILD=mathlib to let Lake compile Mathlib, which takes hours";

fn missing(root: &Path, global: &GlobalArgs) -> Missing {
    if global.frozen {
        return Missing::Nothing;
    }
    // Lake gives its own error for a manifest that zan cannot read.
    let Ok(bytes) = fs::read(root.join(DEFAULT_MANIFEST_FILE)) else {
        return Missing::Nothing;
    };
    let Ok(locked) = zan_manifest::parse(&bytes) else {
        return Missing::Nothing;
    };
    let manifest = match crate::vendor::built(root, &locked) {
        Ok(built) => built.unwrap_or(locked),
        Err(_) => return Missing::Nothing,
    };
    let packages_dir = crate::shared::packages_dir(&manifest);
    let packages_dir = crate::vendor::native(root, &packages_dir);
    let gone: Vec<String> = manifest
        .packages
        .iter()
        .filter(|entry| matches!(entry.source, Source::Git { .. }))
        .map(|entry| entry.name.to_string_unescaped())
        .filter(|name| fs::symlink_metadata(packages_dir.join(name)).is_err())
        .collect();
    let in_mathlib = manifest.name.to_string_unescaped() == MATHLIB;
    match gone.first() {
        None => Missing::Nothing,
        Some(_) if in_mathlib || gone.iter().any(|name| name == MATHLIB) => Missing::Mathlib,
        Some(name) => Missing::Package(name.clone()),
    }
}

/// Clone the packages that are not there, if zan can do that from the
/// manifest alone. If not, Lake clones them.
fn clone(
    root: &Path,
    missing: &Missing,
    global: &GlobalArgs,
    out: &Output,
) -> Result<(), Diagnostic> {
    if !crate::cache_get::zan_can_clone(root) {
        return Ok(());
    }
    let name = match missing {
        Missing::Nothing => return Ok(()),
        Missing::Package(name) => name,
        Missing::Mathlib => MATHLIB,
    };
    out.note(&format!(
        "the package `{name}` is not there yet, so zan clones the packages first"
    ));
    let cx = crate::toolchain::Context::new(global)?;
    let store = zan_store::Store::open(&cx.dirs.cache).map_err(|e| e.to_diagnostic())?;
    crate::update::clone_missing(root, &store, global, out).map(|_| ())
}

/// Clone the packages, and get all build files of Mathlib.
fn get_mathlib(root: &Path, global: &GlobalArgs, out: &Output) -> Result<(), Diagnostic> {
    let args = CacheGetArgs {
        items: Vec::new(),
        service: None,
        rev: None,
        mathlib: true,
        lake: false,
        force: false,
        needed: false,
    };
    crate::cache_get::get_in(root, &args, None, &[], global, out).map_err(|diagnostic| {
        match diagnostic.code() {
            Code::RequestFailed | Code::ArtifactMissing => diagnostic.hint(COMPILE),
            _ => diagnostic,
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const REV: &str = "0123456789012345678901234567890123456789";

    fn project(name: &str, packages: &[&str]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let entries: Vec<String> = packages
            .iter()
            .map(|package| {
                format!(
                    r#"{{"url": "https://up.invalid/{package}", "type": "git", "subDir": null, "scope": "", "rev": "{REV}", "name": "{package}", "manifestFile": "lake-manifest.json", "inputRev": "main", "inherited": false, "configFile": "lakefile.toml"}}"#
                )
            })
            .collect();
        let text = format!(
            r#"{{"version": "1.1.0", "packagesDir": ".lake/packages", "packages": [{}], "name": "{name}", "lakeDir": ".lake"}}"#,
            entries.join(", ")
        );
        fs::write(dir.path().join(DEFAULT_MANIFEST_FILE), text).unwrap();
        dir
    }

    #[test]
    fn the_packages_that_are_not_there() {
        let global = GlobalArgs::default();
        let dir = project("app", &["a", "mathlib"]);
        let root = dir.path();
        assert_eq!(missing(root, &global), Missing::Mathlib);
        let frozen = GlobalArgs {
            frozen: true,
            ..GlobalArgs::default()
        };
        assert_eq!(missing(root, &frozen), Missing::Nothing);
        fs::create_dir_all(root.join(".lake/packages/mathlib")).unwrap();
        assert_eq!(missing(root, &global), Missing::Package("a".to_owned()));
        fs::create_dir_all(root.join(".lake/packages/a")).unwrap();
        assert_eq!(missing(root, &global), Missing::Nothing);
        // A local copy in place of the clone, as with `zan vendor`.
        fs::remove_dir(root.join(".lake/packages/mathlib")).unwrap();
        fs::write(
            root.join(zan_manifest::OVERRIDES_FILE),
            r#"{"version": "1.1.0", "packages": [{"type": "path", "scope": "", "name": "mathlib", "manifestFile": "lake-manifest.json", "inherited": false, "dir": "vendor/mathlib", "configFile": "lakefile.toml"}]}"#,
        )
        .unwrap();
        assert_eq!(missing(root, &global), Missing::Nothing);
    }

    #[test]
    fn a_package_of_mathlib_itself() {
        let dir = project("mathlib", &["batteries"]);
        let global = GlobalArgs::default();
        assert_eq!(missing(dir.path(), &global), Missing::Mathlib);
    }

    #[test]
    fn no_manifest_and_a_bad_one() {
        let dir = tempfile::tempdir().unwrap();
        let global = GlobalArgs::default();
        assert_eq!(missing(dir.path(), &global), Missing::Nothing);
        fs::write(dir.path().join(DEFAULT_MANIFEST_FILE), "{").unwrap();
        assert_eq!(missing(dir.path(), &global), Missing::Nothing);
    }
}
