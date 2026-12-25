//! What the engine needs to know about the workspace.
//!
//! The caller fills these types from the Lake configuration. Each string
//! path must be the text that Lake makes for it, because Lake writes these
//! paths in the log of a trace. For example the `.olean` of `A.B` in a
//! package at `/w` is `/w/.lake/build/lib/lean/A/B.olean`.

use std::ffi::OsString;
use std::path::PathBuf;

use zan_imports::{Name, Part};
use zan_trace::{Glob, LeanOptions, Toolchain};

use crate::Profile;

/// A `lean_lib` of a package.
#[derive(Debug, Clone)]
pub struct Library {
    /// The name of the library.
    pub name: Name,
    /// `LeanLib.srcDir`: the package directory joined with the source
    /// directory, with no `/` at the end.
    pub src_dir: String,
    /// `roots`.
    pub roots: Vec<Name>,
    /// `globs`.
    pub globs: Vec<Glob>,
    /// `LeanLib.leanOptions`: the options of the package, then of the
    /// library.
    pub options: LeanOptions,
    /// `LeanLib.leanArgs`: the `moreLeanArgs` of the package, then of the
    /// library.
    pub lean_args: Vec<String>,
    /// `LeanLib.weakLeanArgs`: the `weakLeanArgs` of the package, then of
    /// the library.
    pub weak_lean_args: Vec<String>,
    /// `platformIndependent` of the library, or else of the package.
    pub platform_independent: Option<bool>,
    /// Why only Lake can build the modules of the library, if it is so:
    /// for example `precompileModules` or `extraDepTargets`. The engine
    /// gives [`crate::Outcome::Fallback`] with this reason when the build
    /// needs a module of the library, also if a source changed after the
    /// caller made its plan.
    pub lake_only: Option<String>,
}

impl Library {
    /// `LeanLib.isBuildableModule`: a glob matches the module, or the
    /// module is under a root that a glob matches.
    pub fn is_buildable(&self, module: &Name) -> bool {
        self.globs.iter().any(|g| g.matches(module))
            || self.roots.iter().any(|root| {
                module.parts().starts_with(root.parts())
                    && self.globs.iter().any(|g| g.matches(root))
            })
    }
}

/// A package of the workspace.
#[derive(Debug, Clone)]
pub struct Package {
    /// `Package.baseName`.
    pub name: Name,
    /// `Package.id?`.
    pub id: Option<String>,
    /// `Package.dir`, as Lake writes it, with no `/` at the end.
    pub dir: String,
    /// `Package.leanLibDir`, such as `/w/.lake/build/lib/lean`.
    pub lib_dir: String,
    /// `Package.irDir`, such as `/w/.lake/build/ir`.
    pub ir_dir: String,
    /// The `lean_lib` targets, in the order of the configuration.
    pub libs: Vec<Library>,
}

/// A module that the build asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    /// The module name.
    pub module: Name,
    /// The index of its package in [`Config::packages`].
    pub package: usize,
    /// The index of its library in [`Package::libs`].
    pub library: usize,
}

/// Everything that the engine needs for one build.
#[derive(Debug, Clone)]
pub struct Config {
    /// The rules of the Lake tag.
    pub profile: Profile,
    /// The toolchain, for the traces.
    pub toolchain: Toolchain,
    /// `System.Platform.target` of the toolchain, if it is known.
    pub platform_target: Option<String>,
    /// The packages in the order of Lake's `Workspace.packages`: the root
    /// first. Lake writes `LEAN_PATH` from this order.
    pub packages: Vec<Package>,
    /// The modules to build. The engine also builds their imports.
    pub targets: Vec<Target>,
    /// The `lean` to run (see [`crate::lean::lean_of_lake`]).
    pub lean: PathBuf,
    /// The environment of Lake. The engine adds `LEAN_PATH` and runs
    /// `lean` with exactly these variables.
    pub env: Vec<(OsString, OsString)>,
    /// The directory where Lake runs.
    pub cwd: PathBuf,
    /// The number of `lean` processes that run at the same time.
    pub jobs: usize,
}

impl Config {
    /// `Workspace.leanPath`: the library directory of each package, the
    /// last package first.
    pub fn lean_path(&self) -> String {
        let dirs: Vec<&str> = self
            .packages
            .iter()
            .rev()
            .map(|p| p.lib_dir.as_str())
            .collect();
        dirs.join(":")
    }
}

/// The path of a module under a directory, with no extension
/// (`modToFilePath`): each part of the name is a directory. `None` for a
/// name that the engine does not take: an empty name, or a part that is
/// empty, `.`, `..` or has a `/`.
pub(crate) fn module_path(name: &Name) -> Option<String> {
    let mut path = String::new();
    for (i, part) in name.parts().iter().enumerate() {
        let text = match part {
            Part::Str(s) => s.as_str(),
            Part::Num(n) => n.as_str(),
        };
        if text.is_empty() || text == "." || text == ".." || text.contains(['/', '\\', '\0']) {
            return None;
        }
        if i > 0 {
            path.push('/');
        }
        path.push_str(text);
    }
    (!path.is_empty()).then_some(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lib(roots: &[&str], globs: Vec<Glob>) -> Library {
        Library {
            name: Name::parse("L"),
            src_dir: "/w".into(),
            roots: roots.iter().map(|r| Name::parse(r)).collect(),
            globs,
            options: LeanOptions::new(),
            lean_args: Vec::new(),
            weak_lean_args: Vec::new(),
            platform_independent: None,
            lake_only: None,
        }
    }

    #[test]
    fn a_root_glob_takes_the_modules_under_it() {
        let l = lib(&["A"], vec![Glob::One(Name::parse("A"))]);
        assert!(l.is_buildable(&Name::parse("A")));
        assert!(l.is_buildable(&Name::parse("A.B")));
        assert!(!l.is_buildable(&Name::parse("AB")));
        let l = lib(&["A"], vec![Glob::Submodules(Name::parse("A.X"))]);
        assert!(l.is_buildable(&Name::parse("A.X.Y")));
        assert!(!l.is_buildable(&Name::parse("A.B")));
    }

    #[test]
    fn a_module_path_has_a_directory_for_each_part() {
        assert_eq!(module_path(&Name::parse("A.B")).as_deref(), Some("A/B"));
        assert_eq!(
            module_path(&Name::parse("A.«my-mod»")).as_deref(),
            Some("A/my-mod")
        );
        assert_eq!(module_path(&Name::parse("A.«..»")), None);
        assert_eq!(module_path(&Name::anonymous()), None);
    }
}
