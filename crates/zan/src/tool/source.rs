//! What the source of a tool says: its executables and its dependencies.
//!
//! zan reads the files itself. The lakefile runs only in [`probe`], for a
//! `lakefile.lean`, after the user allowed the build. All text here is
//! from the authors of the tool, so [`printable`] comes before each
//! message.

use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};

use serde_json::Value;
use zan_errors::{Code, Diagnostic, Exit};
use zan_lakefile::{FieldValue, Fields, LakeVersion, Lakefile, LeanName, TargetKind};
use zan_manifest::Manifest;
use zan_store::Store;

use super::ask::{Tool, printable};
use crate::gc_data::io_error;
use crate::update::Prober;

/// The `buildDir` and the `binDir` of a package that sets none.
const BUILD_DIR: &str = ".lake/build";
const BIN_DIR: &str = "bin";

const LAKEFILE_LEAN: &str = "lakefile.lean";
const LAKEFILE_TOML: &str = "lakefile.toml";
const MANIFEST: &str = "lake-manifest.json";

/// Files of a repository that are longer are an error.
const MAX_FILE: u64 = 8 << 20;

/// The most names in a list, and the most characters of a name.
const MAX_LIST: usize = 20;
const MAX_NAME: usize = 100;

/// An executable target of Lake.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Exe {
    /// The name of the target.
    pub(super) name: String,
    /// The file name of the program, with no `.exe`.
    pub(super) program: String,
}

/// What a lakefile says.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Config {
    pub(super) exes: Vec<Exe>,
    /// The directory of the programs, in the source.
    pub(super) bin: PathBuf,
    /// The package has dependencies.
    requires: bool,
}

/// The files that zan reads before it runs code of the tool.
#[derive(Debug)]
pub(super) struct Source {
    /// The lakefile, or `None` for a `lakefile.lean`.
    pub(super) config: Option<Config>,
    pub(super) manifest: Option<Manifest>,
}

/// The directory of the programs in a package that does not say another.
pub(super) fn usual_bin() -> PathBuf {
    Path::new(BUILD_DIR).join(BIN_DIR)
}

/// Read the source in `dir` with the rules of the Lake of `toolchain`.
pub(super) fn read(dir: &Path, toolchain: &str) -> Result<Source, Diagnostic> {
    // It can give other packages than the manifest does.
    if fs::symlink_metadata(dir.join(zan_manifest::OVERRIDES_FILE)).is_ok() {
        return Err(Diagnostic::new(
            Code::PackagesChange,
            format!(
                "the repository has `{}`, so zan cannot tell which packages Lake builds",
                zan_manifest::OVERRIDES_FILE
            ),
        ));
    }
    let manifest = match file(dir, MANIFEST)? {
        Some(bytes) => {
            Some(zan_manifest::parse(&bytes).map_err(|e| foreign(&e.to_diagnostic(MANIFEST)))?)
        }
        None => None,
    };
    // Lake takes `lakefile.lean` if a package has both.
    if file(dir, LAKEFILE_LEAN)?.is_some() {
        return Ok(Source {
            config: None,
            manifest,
        });
    }
    let Some(bytes) = file(dir, LAKEFILE_TOML)? else {
        return Err(Diagnostic::new(
            Code::NoProject,
            "the repository has no lakefile, so Lake cannot build it",
        )
        .detail(format!(
            "there is no `{LAKEFILE_LEAN}` and no `{LAKEFILE_TOML}` at its root"
        )));
    };
    let text = String::from_utf8_lossy(&bytes);
    let lake = LakeVersion::of_toolchain(toolchain).unwrap_or(LakeVersion::OLDEST);
    let lakefile =
        Lakefile::parse(LAKEFILE_TOML, &text, lake).map_err(|e| foreign(&e.to_diagnostic()))?;
    let config = lakefile.config();
    let exes = config
        .targets
        .iter()
        .filter(|target| target.kind == TargetKind::LeanExe)
        .map(|target| exe(&target.name, field(&target.fields, "exeName")))
        .collect();
    let package = |key: &str| field(&config.package, key);
    let config = config_of(exes, &package, !config.requires.is_empty())?;
    config.check(manifest.as_ref())?;
    Ok(Source {
        config: Some(config),
        manifest,
    })
}

/// Run the `lakefile.lean` in `dir` with the toolchain in `toolchain`, and
/// read what it says.
pub(super) fn probe(
    store: &Store,
    dir: &Path,
    toolchain: &Path,
    manifest: Option<&Manifest>,
) -> Result<Config, Diagnostic> {
    let mut prober = Prober::new(store, dir, || Ok(toolchain.to_path_buf()));
    let (probe, lean) = prober
        .project()
        .map_err(|e| Diagnostic::new(e.code, e.message.clone()))?;
    let loaded = probe
        .load(lean, &zan_probe::Request::new(dir, LAKEFILE_LEAN))
        .map_err(|e| foreign(&e.to_diagnostic()))?;
    let output = loaded.output;
    let text = |map: &Value, key: &str| map.get(key).and_then(Value::as_str).map(str::to_owned);
    let exes = output
        .lean_exes()
        .iter()
        .filter_map(|target| {
            let name = LeanName::parse(target.get("name")?.as_str()?);
            Some(exe(&name, text(target, "exeName")))
        })
        .collect();
    let package = |key: &str| {
        let value = output.package().get(key)?;
        value.as_str().map(str::to_owned)
    };
    let config = config_of(exes, &package, !output.requires().is_empty())?;
    config.check(manifest)?;
    Ok(config)
}

impl Config {
    /// Lake would choose the dependencies itself if there is no manifest,
    /// and zan could not name them.
    fn check(&self, manifest: Option<&Manifest>) -> Result<(), Diagnostic> {
        if self.requires && manifest.is_none() {
            return Err(Diagnostic::new(
                Code::PackagesChange,
                format!("the repository has dependencies but no `{MANIFEST}`"),
            )
            .detail("Lake would take the newest commits of the dependencies, and nobody tested the tool with them"));
        }
        Ok(())
    }

    /// The executable that the user asks for: the one of `--exe`, else the
    /// only one, else the one with the name of the repository.
    pub(super) fn choose(&self, tool: &Tool, version: Option<&str>) -> Result<Exe, Diagnostic> {
        let exes = &self.exes;
        let found = if let Some(want) = &tool.exe {
            let by_program = || exes.iter().find(|exe| exe.program == *want);
            exes.iter()
                .find(|exe| exe.name == *want)
                .or_else(by_program)
        } else if let [one] = exes.as_slice() {
            Some(one)
        } else {
            let named = |name: &str| name.eq_ignore_ascii_case(&tool.repo);
            exes.iter()
                .find(|exe| named(&exe.name))
                .or_else(|| exes.iter().find(|exe| named(&exe.program)))
        };
        if let Some(exe) = found {
            return exe.checked();
        }
        if exes.is_empty() {
            return Err(Diagnostic::new(
                Code::UnknownTarget,
                format!("{} has no executable, so it is not a tool", tool.name),
            )
            .detail("its lakefile has no `lean_exe`"));
        }
        let error = Diagnostic::new(
            Code::UnknownTarget,
            match &tool.exe {
                Some(want) => format!("{} has no executable `{}`", tool.name, printable(want)),
                None => format!(
                    "{} has {} executables, and none has the name of the repository",
                    tool.name,
                    exes.len()
                ),
            },
        )
        .detail(format!("the executables are {}", list(exes)))
        .exit(Exit::Usage);
        Err(match exes.iter().find(|exe| exe.checked().is_ok()) {
            Some(first) => error.hint(format!(
                "Run one of them, for example `{}`",
                tool.command_for(&first.name, version)
            )),
            None => error,
        })
    }
}

impl Exe {
    /// The executable with this name, if zan cannot read the lakefile.
    pub(super) fn named(name: &str) -> Result<Self, Diagnostic> {
        exe(&LeanName::legal_or_simple(name), None).checked()
    }

    /// The executable, if its names are safe as a word for Lake and as a
    /// file name.
    fn checked(&self) -> Result<Self, Diagnostic> {
        let target = !self.name.starts_with('-')
            && !self.name.is_empty()
            && self
                .name
                .chars()
                .all(|c| c.is_alphanumeric() || "_-.!?'".contains(c));
        if target && is_file_name(&self.program) {
            return Ok(self.clone());
        }
        Err(Diagnostic::new(
            Code::UnknownTarget,
            format!(
                "zan cannot run an executable with the name `{}`",
                cut(&self.name)
            ),
        )
        .detail(format!("its program has the name `{}`", cut(&self.program))))
    }
}

/// `name` is the name of a file in a directory, on each system.
pub(super) fn is_file_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && !name.contains(|c: char| c.is_control() || "/\\:*?\"<>|".contains(c))
}

/// The first characters of `text`, with escapes.
pub(super) fn cut(text: &str) -> String {
    let short: String = text.chars().take(MAX_NAME).collect();
    let more = if short.len() < text.len() { "..." } else { "" };
    format!("{}{more}", printable(&short))
}

/// The names of the executables, for a message.
fn list(exes: &[Exe]) -> String {
    let names: Vec<String> = exes
        .iter()
        .take(MAX_LIST)
        .map(|exe| format!("`{}`", cut(&exe.name)))
        .collect();
    let more = match exes.len().saturating_sub(MAX_LIST) {
        0 => String::new(),
        more => format!(" and {more} more"),
    };
    format!("{}{more}", names.join(", "))
}

fn exe(name: &LeanName, program: Option<String>) -> Exe {
    Exe {
        name: name.plain(),
        program: program.unwrap_or_else(|| name.with_sep("-")),
    }
}

/// The text of a field.
fn field(fields: &Fields, key: &str) -> Option<String> {
    match fields.get(key)? {
        FieldValue::String(text) | FieldValue::OptString(Some(text)) => Some(text.clone()),
        _ => None,
    }
}

/// The parts of a lakefile that zan needs. `package` gives the text of a
/// field of the package.
fn config_of(
    exes: Vec<Exe>,
    package: &dyn Fn(&str) -> Option<String>,
    requires: bool,
) -> Result<Config, Diagnostic> {
    let bin = Path::new(package("buildDir").as_deref().unwrap_or(BUILD_DIR))
        .join(package("binDir").as_deref().unwrap_or(BIN_DIR));
    let inside = |part| matches!(part, Component::Normal(_) | Component::CurDir);
    if !bin.components().all(inside) {
        return Err(Diagnostic::new(
            Code::LakefileInvalid,
            "Lake would put the program outside the build directory of zan",
        )
        .detail(format!(
            "the lakefile gives `{}`",
            cut(&bin.to_string_lossy())
        )));
    }
    Ok(Config {
        exes,
        bin,
        requires,
    })
}

/// The bytes of a file at the root of the source, or `None` if it is not
/// there. A link to a file outside the source is an error: its text could
/// be in a message.
pub(super) fn file(dir: &Path, name: &str) -> Result<Option<Vec<u8>>, Diagnostic> {
    let path = dir.join(name);
    match fs::symlink_metadata(&path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(io_error("read", &path, e)),
        Ok(_) => {}
    }
    let root = fs::canonicalize(dir).map_err(|e| io_error("read", dir, e))?;
    let good = fs::canonicalize(&path).ok().filter(|real| {
        real.starts_with(&root)
            && fs::metadata(real).is_ok_and(|meta| meta.is_file() && meta.len() <= MAX_FILE)
    });
    let Some(real) = good else {
        return Err(Diagnostic::new(
            Code::LakefileInvalid,
            format!("`{name}` of the repository is not a usual file"),
        ));
    };
    fs::read(&real)
        .map(Some)
        .map_err(|e| io_error("read", &path, e))
}

/// `error` about a file of the tool, with escapes in its text. The hints
/// are for a project of the user, so they are not in it.
pub(super) fn foreign(error: &Diagnostic) -> Diagnostic {
    let mut out = Diagnostic::new(error.code(), printable(error.message()));
    for detail in error
        .details()
        .iter()
        .flat_map(|d| d.lines())
        .take(MAX_LIST)
    {
        out = out.detail(printable(detail));
    }
    for cause in error.causes() {
        out = out.cause(printable(cause));
    }
    out
}

#[cfg(test)]
mod tests {
    use zan_cli::args::GlobalArgs;

    use super::super::ask::Ask;
    use super::*;

    const LEAN: &str = "leanprover/lean4:v4.36.0";

    fn tool(text: &str, exe: Option<&str>) -> Tool {
        let global: GlobalArgs = zan_cli::parse(["zan", "tool", "run", "x"]).unwrap().global;
        Ask::parse(text, exe, &global).unwrap().tool
    }

    fn source(files: &[(&str, &str)]) -> Result<Source, Diagnostic> {
        let tmp = tempfile::tempdir().unwrap();
        for (name, text) in files {
            let path = tmp.path().join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }
        read(tmp.path(), LEAN)
    }

    fn config(toml: &str) -> Config {
        source(&[(LAKEFILE_TOML, toml)]).unwrap().config.unwrap()
    }

    fn exes(names: &[&str]) -> String {
        names.iter().fold(String::new(), |all, name| {
            let name = name.replace('\u{1b}', "\\u001b");
            all + &format!("[[lean_exe]]\nname = \"{name}\"\n")
        })
    }

    #[test]
    fn the_executable() {
        let choose = |names: &[&str], exe: Option<&str>| {
            config(&format!("name = \"x\"\n{}", exes(names))).choose(&tool("a/My-Tool", exe), None)
        };
        let name = |names: &[&str], exe| choose(names, exe).unwrap().name;
        assert_eq!(name(&["one"], None), "one");
        assert_eq!(name(&["one", "my-tool"], None), "my-tool");
        assert_eq!(name(&["one", "my-tool"], Some("one")), "one");
        // The program of `my.tool` is `my-tool`.
        assert_eq!(name(&["one", "my.tool"], None), "my.tool");
        assert_eq!(name(&["one", "my.tool"], Some("my-tool")), "my.tool");

        let error = choose(&["-x", "one", "two"], None).unwrap_err();
        assert_eq!(error.code(), Code::UnknownTarget);
        assert_eq!(error.details(), ["the executables are `-x`, `one`, `two`"]);
        assert_eq!(
            error.hints(),
            ["Run one of them, for example `zanx --exe one a/My-Tool`"]
        );
        let error = choose(&["one"], Some("two")).unwrap_err();
        assert!(error.message().contains("no executable `two`"), "{error:?}");
        assert_eq!(choose(&[], None).unwrap_err().hints(), [""; 0]);
        for bad in ["-x", "a b", "a/b", "\u{1b}[2J", "@a", "+a", "a:b"] {
            let error = choose(&[bad], None).unwrap_err();
            assert_eq!(error.code(), Code::UnknownTarget, "{bad}");
            assert!(!error.message().contains('\u{1b}'));
        }
        let many: Vec<String> = (0..30).map(|i| format!("e{i}")).collect();
        let many: Vec<&str> = many.iter().map(String::as_str).collect();
        let error = choose(&many, None).unwrap_err();
        assert!(error.details()[0].ends_with("`e19` and 10 more"));
    }

    #[test]
    fn the_place_of_the_program() {
        let text = "name = \"x\"\nbuildDir = \"out\"\nbinDir = \"./b\"\n\
                    [[lean_exe]]\nname = \"a\"\nexeName = \"p\"\n";
        let found = config(text);
        assert_eq!(found.bin, Path::new("out/./b"));
        assert_eq!(found.exes[0].program, "p");
        assert_eq!(config("name = \"x\"\n").bin, usual_bin());
        for bad in ["binDir = \"../../../x\"", "buildDir = \"/tmp\""] {
            let error = source(&[(LAKEFILE_TOML, &format!("name = \"x\"\n{bad}\n"))]).unwrap_err();
            assert_eq!(error.code(), Code::LakefileInvalid, "{bad}");
        }
        let bad = "name = \"x\"\n[[lean_exe]]\nname = \"a\"\nexeName = \"../p\"\n";
        assert!(config(bad).choose(&tool("a/b", None), None).is_err());
    }

    #[test]
    fn the_files_that_zan_needs() {
        let code = |files: &[(&str, &str)]| source(files).unwrap_err().code();
        assert_eq!(code(&[]), Code::NoProject);
        let requires = "name = \"x\"\n[[require]]\nname = \"y\"\nscope = \"z\"\n";
        assert_eq!(code(&[(LAKEFILE_TOML, requires)]), Code::PackagesChange);
        let usual = (LAKEFILE_TOML, "name = \"x\"\n");
        assert_eq!(
            code(&[usual, (zan_manifest::OVERRIDES_FILE, "{}")]),
            Code::PackagesChange
        );
        let error = source(&[(LAKEFILE_TOML, "\u{1b}[2J")]).unwrap_err();
        assert_eq!(error.code(), Code::LakefileInvalid);
        let shown = format!("{:?}{:?}", error.message(), error.details());
        assert!(!shown.contains('\u{1b}'), "{shown}");
        assert_eq!(error.hints(), [""; 0]);
        assert_eq!(code(&[usual, (MANIFEST, "{")]), Code::ManifestUnreadable);
        // `lakefile.lean` wins, and zan does not run it here.
        let found = source(&[usual, (LAKEFILE_LEAN, "import Lake")]).unwrap();
        assert_eq!(found.config, None);
    }

    #[cfg(unix)]
    #[test]
    fn a_link_to_a_file_outside_the_source() {
        let tmp = tempfile::tempdir().unwrap();
        fs::write(tmp.path().join("secret"), "name = \"x\"\n").unwrap();
        let dir = tmp.path().join("src");
        fs::create_dir(&dir).unwrap();
        std::os::unix::fs::symlink("../secret", dir.join(LAKEFILE_TOML)).unwrap();
        assert_eq!(read(&dir, LEAN).unwrap_err().code(), Code::LakefileInvalid);
        zan_fs::remove_file(dir.join(LAKEFILE_TOML)).unwrap();
        fs::write(dir.join("real"), "name = \"x\"\n").unwrap();
        std::os::unix::fs::symlink("real", dir.join(LAKEFILE_TOML)).unwrap();
        assert!(read(&dir, LEAN).is_ok());
    }
}
