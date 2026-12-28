//! What the engine needs to know about the workspace.
//!
//! The caller fills these types from the Lake configuration. Each string
//! path must be the text that Lake makes for it, because Lake writes these
//! paths in the log of a trace. For example the `.olean` of `A.B` in a
//! package at `/w` is `/w/.lake/build/lib/lean/A/B.olean`. On Windows the
//! paths have `\`, and the letter of the drive is upper case: `C:\w`.

use std::ffi::OsString;
use std::path::{MAIN_SEPARATOR, PathBuf};

use zan_hash::Hash;
use zan_imports::{Name, Part};
use zan_trace::{Glob, LeanOptions, Toolchain};

use crate::{Limit, Profile};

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
    /// The hash of the job of the one custom target that the library needs
    /// (`needs` or `extraDepTargets`), if the caller computed it and Lake
    /// runs no command for it. The `extraDep` input of each module of the
    /// library then has the job as one leaf, as in Lake. With `None`, the
    /// library needs no custom target.
    pub extra_dep: Option<Hash>,
    /// `requiresModuleSystem` of the library or of the package: Lake warns
    /// about a file that imports the library and has no `module` in its
    /// header.
    pub requires_module_system: bool,
    /// `allowNonModules` of the library: Lake gives its files no such
    /// warning.
    pub allow_non_modules: bool,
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

    /// Whether the engine builds a module the same in this library and in
    /// `other`: all settings but the name, the roots and the globs are the
    /// same.
    pub fn builds_like(&self, other: &Library) -> bool {
        let Library {
            name: _,
            src_dir,
            roots: _,
            globs: _,
            options,
            lean_args,
            weak_lean_args,
            platform_independent,
            lake_only,
            extra_dep,
            requires_module_system,
            allow_non_modules,
        } = self;
        *src_dir == other.src_dir
            && *options == other.options
            && *lean_args == other.lean_args
            && *weak_lean_args == other.weak_lean_args
            && *platform_independent == other.platform_independent
            && *lake_only == other.lake_only
            && *extra_dep == other.extra_dep
            && *requires_module_system == other.requires_module_system
            && *allow_non_modules == other.allow_non_modules
    }
}

/// The indices of the package and of the library that has `module`: `None`
/// if no library has it.
///
/// Lake builds a module of a package one time, with the settings of the
/// library that asks for it first. So if more than one library has the
/// module, all must be in one package and build it the same. Then this is
/// the last one, as in `Package.findModule?`. Else it is an error.
pub fn library_of(packages: &[Package], module: &Name) -> Result<Option<(usize, usize)>, String> {
    let mut found: Option<(usize, usize)> = None;
    for (p, package) in packages.iter().enumerate() {
        for (l, lib) in package.libs.iter().enumerate() {
            if !lib.is_buildable(module) {
                continue;
            }
            if let Some((q, k)) = found {
                let other = &packages[q].libs[k];
                if q != p {
                    return Err(format!(
                        "the packages {} and {} both have {module}",
                        packages[q].name, package.name
                    ));
                }
                if !lib.builds_like(other) {
                    return Err(different(module, &other.name, &lib.name));
                }
            }
            found = Some((p, l));
        }
    }
    Ok(found)
}

/// Why the engine does not build a module that two targets have.
pub fn different(module: &Name, one: &Name, other: &Name) -> String {
    format!("{one} and {other} both have {module}, with different settings")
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
    /// The modules to build. The engine also builds their imports. The order
    /// has an effect: it decides which library the trace of a module names.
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
    /// The memory that these processes can use at the same time.
    pub memory: Limit,
    /// The file with the time and the memory of each module in the last
    /// builds. The engine reads it, and writes it after a build. `None`
    /// means no file.
    pub history: Option<PathBuf>,
    /// Stop at the first module that fails. The engine then also stops the
    /// `lean` processes that run at this time.
    pub fail_fast: bool,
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
        dirs.join(if cfg!(windows) { ";" } else { ":" })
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
            path.push(MAIN_SEPARATOR);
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
            extra_dep: None,
            requires_module_system: false,
            allow_non_modules: false,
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

    fn package(name: &str, libs: Vec<Library>) -> Package {
        Package {
            name: Name::parse(name),
            id: None,
            dir: "/w".into(),
            lib_dir: "/w/.lake/build/lib/lean".into(),
            ir_dir: "/w/.lake/build/ir".into(),
            libs,
        }
    }

    #[test]
    fn libraries_with_the_same_settings_can_share_a_module() {
        let named = |name: &str, glob| Library {
            name: Name::parse(name),
            ..lib(&[name], vec![glob])
        };
        let all = || named("A", Glob::One(Name::parse("A")));
        let part = || named("A.B", Glob::Submodules(Name::parse("A.B")));
        let of = |packages: &[Package], module| library_of(packages, &Name::parse(module));

        let same = [package("p", vec![all(), part()])];
        assert_eq!(of(&same, "A.C"), Ok(Some((0, 0))));
        assert_eq!(of(&same, "A.B.C"), Ok(Some((0, 1))));
        assert_eq!(of(&same, "B"), Ok(None));

        let mut other = part();
        other.weak_lean_args.push("-DmaxRecDepth=2".into());
        let different = [package("p", vec![all(), other])];
        assert_eq!(of(&different, "A.C"), Ok(Some((0, 0))));
        assert_eq!(
            of(&different, "A.B.C").unwrap_err(),
            "A and A.B both have A.B.C, with different settings"
        );

        let two = [package("p", vec![all()]), package("q", vec![part()])];
        assert_eq!(
            of(&two, "A.B.C").unwrap_err(),
            "the packages p and q both have A.B.C"
        );
    }

    #[test]
    fn a_module_path_has_a_directory_for_each_part() {
        let path = |name| module_path(&Name::parse(name)).map(|p| p.replace(MAIN_SEPARATOR, "/"));
        assert_eq!(path("A.B").as_deref(), Some("A/B"));
        assert_eq!(path("A.«my-mod»").as_deref(), Some("A/my-mod"));
        assert_eq!(module_path(&Name::parse("A.«..»")), None);
        assert_eq!(module_path(&Name::anonymous()), None);
    }
}
