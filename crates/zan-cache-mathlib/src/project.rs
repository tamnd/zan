//! The project: its manifest, its packages and the search path for Lean
//! sources.
//!
//! `lake exe cache` gets the search path from `LEAN_SRC_PATH`, which Lake
//! makes from the directories of the packages. zan makes the same list from
//! `lake-manifest.json`: the project directory and the directory of each
//! package. The Mathlib packages keep their sources at the top of the
//! package, so this is the same list for every module that the cache has.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use zan_imports::Name;
use zan_manifest::{Manifest, OVERRIDES_FILE, PackageEntry, Source};

use crate::error::{Error, Mismatch};

/// The name of the manifest file.
pub const MANIFEST: &str = "lake-manifest.json";

/// The name of the toolchain file.
pub const TOOLCHAIN: &str = "lean-toolchain";

/// The default directory of the packages, relative to the project.
pub const PACKAGES_DIR: &str = ".lake/packages";

/// The directory of the build files of a package, relative to the package.
pub const LIB_DIR: &str = ".lake/build/lib/lean";

/// A Lake project that depends on Mathlib, or Mathlib itself.
#[derive(Debug, Clone)]
pub struct Project {
    root: PathBuf,
    manifest: Manifest,
    /// The manifest with the entries of [`OVERRIDES_FILE`], in the same
    /// order. Lake builds these sources.
    built: Manifest,
    search_path: Vec<PathBuf>,
    mathlib: PathBuf,
    is_mathlib: bool,
}

impl Project {
    /// Read the project in `root`. `root` is the directory of the lakefile.
    ///
    /// Each package of the manifest must be on disk, and one of them (or
    /// the project) must have `Mathlib.lean`.
    pub fn open(root: &Path) -> Result<Self, Error> {
        let manifest = read_manifest(&root.join(MANIFEST))?;
        // As `lake exe cache`, the check of the commits uses the manifest
        // with no overrides.
        let built = match read_manifest(&root.join(OVERRIDES_FILE)) {
            Ok(overrides) => manifest.with_overrides(&overrides),
            Err(Error::NoManifest(_)) => None,
            Err(e) => return Err(e),
        }
        .unwrap_or_else(|| manifest.clone());
        let packages_dir = manifest
            .packages_dir
            .clone()
            .unwrap_or_else(|| PACKAGES_DIR.to_owned());
        let mut search_path = Vec::with_capacity(manifest.packages.len() + 1);
        for entry in &built.packages {
            let dir = package_dir(&packages_dir, entry);
            if !root.join(&dir).is_dir() {
                return Err(Error::PackageMissing {
                    name: entry.name.to_string_unescaped(),
                    dir,
                });
            }
            search_path.push(dir);
        }
        // Lake puts the root package last.
        search_path.push(PathBuf::from("."));
        let is_mathlib = root.join("Mathlib").is_dir();
        let mathlib = search_path
            .iter()
            .find(|dir| root.join(dir).join("Mathlib.lean").is_file())
            .cloned()
            .ok_or(Error::NoMathlib)?;
        Ok(Project {
            root: root.to_path_buf(),
            manifest,
            built,
            search_path,
            mathlib,
            is_mathlib,
        })
    }

    /// The directory of the project.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The manifest of the project.
    pub fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    /// The search path for Lean sources, relative to the project. The
    /// project itself is `.`.
    pub fn search_path(&self) -> &[PathBuf] {
        &self.search_path
    }

    /// The directory of the Mathlib package, relative to the project. It is
    /// `.` when the project is Mathlib.
    pub fn mathlib_dir(&self) -> &Path {
        &self.mathlib
    }

    /// The packages that are not where Mathlib has them. The key is the
    /// directory of the package in the search path, and the value is the
    /// one in Mathlib, for example `.lake/packages/batteries`. The paths in
    /// the `.ltar` files start with it.
    pub(crate) fn moved(&self) -> BTreeMap<PathBuf, PathBuf> {
        self.manifest
            .packages
            .iter()
            .zip(&self.search_path)
            .filter_map(|(entry, dir)| {
                let inside = match &entry.source {
                    Source::Git { .. } => package_dir(PACKAGES_DIR, entry),
                    Source::Path { .. } => {
                        Path::new(PACKAGES_DIR).join(entry.name.to_string_unescaped())
                    }
                };
                (*dir != inside).then(|| (dir.clone(), inside))
            })
            .collect()
    }

    /// The project is Mathlib itself: it has a `Mathlib` directory.
    pub fn is_mathlib(&self) -> bool {
        self.is_mathlib
    }

    /// The entry of the search path that has the root of `module`: the
    /// first entry `p` where `p/<root>` is a directory or `p/<root>.lean`
    /// is a file. This is `findWithExtBase` of the Mathlib cache.
    pub fn source_dir(&self, module: &Name) -> Option<&Path> {
        let root = module.parts().first()?;
        let root = Name::from_parts(vec![root.clone()]).to_string_unescaped();
        self.search_path
            .iter()
            .find(|entry| {
                let dir = self.root.join(entry);
                dir.join(&root).is_dir() || dir.join(format!("{root}.lean")).is_file()
            })
            .map(PathBuf::as_path)
    }

    /// The commit that the manifest pins for the entry `entry` of the search
    /// path, or `None` if the entry is the project or a path package.
    pub(crate) fn git_rev(&self, entry: &Path) -> Option<&str> {
        let index = self.search_path.iter().position(|dir| dir == entry)?;
        match &self.built.packages.get(index)?.source {
            Source::Git { rev, .. } => Some(rev),
            Source::Path { .. } => None,
        }
    }

    /// Check what `lake exe cache get` checks in a project that is not
    /// Mathlib: the project and Mathlib use the same toolchain, and the
    /// shared packages have the same sources.
    pub fn check(&self) -> Result<(), Error> {
        if self.is_mathlib {
            return Ok(());
        }
        let mathlib_file = self.mathlib.join(TOOLCHAIN);
        let project = read_text(&self.root.join(TOOLCHAIN))?;
        let mathlib = read_text(&self.root.join(&mathlib_file))?;
        if project.trim_ascii() != mathlib.trim_ascii() {
            return Err(Error::ToolchainMismatch {
                project: project.trim_ascii().to_owned(),
                mathlib: mathlib.trim_ascii().to_owned(),
                file: mathlib_file,
            });
        }
        let theirs = read_manifest(&self.root.join(&self.mathlib).join(MANIFEST))?;
        let mismatches = mismatches(&self.manifest, &theirs);
        if mismatches.is_empty() {
            Ok(())
        } else {
            Err(Error::ManifestMismatch(mismatches))
        }
    }

    /// Each Git package is at the commit that the manifest pins. zan reads
    /// `.git/HEAD` of each package. Lake checks out a package at a commit,
    /// so `HEAD` holds the commit hash. A branch in `HEAD` gives `false`.
    pub fn checked_out(&self) -> bool {
        let packages_dir = self
            .manifest
            .packages_dir
            .as_deref()
            .unwrap_or(PACKAGES_DIR);
        self.built.packages.iter().all(|entry| match &entry.source {
            Source::Path { .. } => true,
            Source::Git { rev, .. } => {
                let head = self
                    .root
                    .join(packages_dir)
                    .join(entry.name.to_string_unescaped())
                    .join(".git/HEAD");
                fs::read_to_string(head).is_ok_and(|text| text.trim() == rev)
            }
        })
    }
}

/// The directory of a package, relative to the project, as Lake makes it.
fn package_dir(packages_dir: &str, entry: &PackageEntry) -> PathBuf {
    match &entry.source {
        Source::Path { dir, .. } => PathBuf::from(dir),
        Source::Git { sub_dir, .. } => {
            let dir = Path::new(packages_dir).join(entry.name.to_string_unescaped());
            match sub_dir {
                Some(sub) if !sub.is_empty() => dir.join(sub),
                _ => dir,
            }
        }
    }
}

/// The shared packages with different sources, as
/// `checkForManifestMismatch` of the Mathlib cache finds them.
fn mismatches(project: &Manifest, mathlib: &Manifest) -> Vec<Mismatch> {
    let mut out = Vec::new();
    for theirs in &mathlib.packages {
        let Some(ours) = project.packages.iter().find(|e| e.name == theirs.name) else {
            continue;
        };
        let same = match (&theirs.source, &ours.source) {
            (
                Source::Git {
                    url: url_a,
                    rev: rev_a,
                    sub_dir: sub_a,
                    ..
                },
                Source::Git {
                    url: url_b,
                    rev: rev_b,
                    sub_dir: sub_b,
                    ..
                },
            ) => url_a == url_b && rev_a == rev_b && sub_a == sub_b,
            (Source::Path { dir: a, .. }, Source::Path { dir: b, .. }) => a == b,
            _ => false,
        };
        if !same {
            out.push(Mismatch {
                name: theirs.name.to_string(),
                project: describe(&ours.source),
                mathlib: describe(&theirs.source),
                inherited: ours.inherited,
            });
        }
    }
    // Lake reports the direct dependencies first.
    out.sort_by_key(|m| m.inherited);
    out
}

/// A short text for the source of a package.
fn describe(source: &Source) -> String {
    match source {
        Source::Git { rev, .. } => rev.chars().take(12).collect(),
        Source::Path { dir, .. } => format!("path:{dir}"),
    }
}

fn read_manifest(path: &Path) -> Result<Manifest, Error> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(Error::NoManifest(path.to_path_buf()));
        }
        Err(e) => return Err(Error::io("read", path, e)),
    };
    zan_manifest::parse(&bytes).map_err(|source| Error::Manifest {
        path: path.to_path_buf(),
        source,
    })
}

fn read_text(path: &Path) -> Result<String, Error> {
    fs::read_to_string(path).map_err(|e| Error::io("read", path, e))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn manifest(packages: &str) -> Manifest {
        let text = format!(
            r#"{{"version": "1.1.0", "packagesDir": ".lake/packages", "packages": [{packages}], "name": "x", "lakeDir": ".lake"}}"#
        );
        zan_manifest::parse_str(&text).unwrap()
    }

    fn git(name: &str, rev: &str, inherited: bool) -> String {
        format!(
            r#"{{"url": "https://github.com/a/{name}", "type": "git", "subDir": null, "scope": "", "rev": "{rev}", "name": "{name}", "manifestFile": "lake-manifest.json", "inputRev": "main", "inherited": {inherited}, "configFile": "lakefile.lean"}}"#
        )
    }

    #[test]
    fn mismatches_compare_url_rev_and_sub_dir() {
        let project = manifest(
            &[
                git("mathlib", "aaa", false),
                git("batteries", "bbb", true),
                git("Qq", "ccc", false),
            ]
            .join(","),
        );
        let mathlib =
            manifest(&[git("batteries", "bbx", false), git("Qq", "ccc", false)].join(","));
        let found = mismatches(&project, &mathlib);
        assert_eq!(
            found,
            [Mismatch {
                name: "batteries".into(),
                project: "bbb".into(),
                mathlib: "bbx".into(),
                inherited: true,
            }]
        );
    }

    #[test]
    fn package_dirs_follow_lake() {
        let m = manifest(&git("mathlib", "aaa", false));
        assert_eq!(
            package_dir(".lake/packages", &m.packages[0]),
            Path::new(".lake/packages/mathlib")
        );
    }
}
