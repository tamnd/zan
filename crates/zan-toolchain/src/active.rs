//! Which toolchain is active in a directory, and why.
//!
//! The order is the order of elan 4.5.0 (`proxy_mode.rs` and `config.rs`):
//!
//! 1. a `+<toolchain>` argument or `--toolchain`;
//! 2. `ZAN_TOOLCHAIN`, then `ELAN_TOOLCHAIN`;
//! 3. a walk from the current directory to the root. In each directory,
//!    the override of zan, the override of elan, `lean-toolchain`,
//!    `leanpkg.toml`, and last a check if the directory is a toolchain;
//! 4. the default toolchain of zan, then the default of elan.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use toml_edit::DocumentMut;
use zan_version::ToolchainName;

use crate::dirs::has_lean;
use crate::resolve::parse_in;
use crate::settings::{Owner, Settings};
use crate::{Dirs, Error, Receipt, Source};

/// The inputs of a resolution that do not come from files.
#[derive(Debug, Clone, Copy)]
pub struct Request<'a> {
    /// The `+<toolchain>` argument or `--toolchain`.
    pub argument: Option<&'a str>,
    /// The value of `ZAN_TOOLCHAIN`.
    pub zan_toolchain: Option<&'a str>,
    /// The value of `ELAN_TOOLCHAIN`.
    pub elan_toolchain: Option<&'a str>,
    /// The directory where the walk starts.
    pub cwd: &'a Path,
}

/// Why a toolchain is active.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reason {
    /// A `+<toolchain>` argument or `--toolchain`.
    Argument,
    /// An environment variable. The value is the name of the variable.
    Environment(&'static str),
    /// An override for a directory.
    Override {
        /// The directory of the override.
        dir: PathBuf,
        /// The tool that set the override.
        owner: Owner,
    },
    /// A `lean-toolchain` file.
    ToolchainFile(PathBuf),
    /// The `package.lean_version` key of a `leanpkg.toml` file.
    LeanpkgFile(PathBuf),
    /// The directory is in a toolchain.
    InToolchainDirectory(PathBuf),
    /// The default toolchain.
    Default(Owner),
}

impl Reason {
    /// The kind of the reason in JSON output: `argument`, `environment`,
    /// `override`, `toolchain-file`, `leanpkg-file`, `in-toolchain-dir` or
    /// `default`.
    pub fn kind(&self) -> &'static str {
        match self {
            Reason::Argument => "argument",
            Reason::Environment(_) => "environment",
            Reason::Override { .. } => "override",
            Reason::ToolchainFile(_) => "toolchain-file",
            Reason::LeanpkgFile(_) => "leanpkg-file",
            Reason::InToolchainDirectory(_) => "in-toolchain-dir",
            Reason::Default(_) => "default",
        }
    }

    /// The file or the directory of the reason, if it has one.
    pub fn path(&self) -> Option<&Path> {
        match self {
            Reason::Override { dir: path, .. }
            | Reason::ToolchainFile(path)
            | Reason::LeanpkgFile(path)
            | Reason::InToolchainDirectory(path) => Some(path),
            Reason::Argument | Reason::Environment(_) | Reason::Default(_) => None,
        }
    }
}

/// The active toolchain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Active {
    /// The name as the source wrote it, trimmed.
    pub text: String,
    /// The parsed name. A channel is not resolved yet.
    pub name: ToolchainName,
    /// Why the toolchain is active.
    pub reason: Reason,
}

/// What zan found in one directory of the walk.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Check {
    /// The directory.
    pub dir: PathBuf,
    /// The override for the directory.
    pub override_name: Option<(String, Owner)>,
    /// The first line of `lean-toolchain`, trimmed.
    pub toolchain_file: Option<String>,
    /// `package.lean_version` in `leanpkg.toml`.
    pub leanpkg_file: Option<String>,
    /// True if the directory is a toolchain.
    pub toolchain_dir: bool,
}

/// The result of a resolution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resolution {
    /// The active toolchain.
    pub active: Active,
    /// The directories of the walk, from the start to the directory that
    /// decided. Empty if the walk did not run.
    pub walk: Vec<Check>,
}

/// Find the active toolchain.
///
/// The function reads files and never uses the network. It does not
/// resolve channels and does not install toolchains.
pub fn active(
    request: &Request<'_>,
    dirs: &Dirs,
    settings: &Settings,
) -> Result<Resolution, Error> {
    let base = command_line_base(request.cwd);
    let from = |text: &str, reason: Reason| -> Result<Resolution, Error> {
        let text = text.trim();
        Ok(Resolution {
            active: Active {
                text: text.to_owned(),
                name: parse_in(text, &base, dirs)?,
                reason,
            },
            walk: Vec::new(),
        })
    };
    if let Some(text) = request.argument {
        return from(text, Reason::Argument);
    }
    if let Some(text) = request.zan_toolchain.filter(|s| !s.is_empty()) {
        return from(text, Reason::Environment("ZAN_TOOLCHAIN"));
    }
    if let Some(text) = request.elan_toolchain.filter(|s| !s.is_empty()) {
        return from(text, Reason::Environment("ELAN_TOOLCHAIN"));
    }
    let mut walk = Vec::new();
    if let Some(active) = walk_up(request.cwd, &base, dirs, settings, &mut walk)? {
        return Ok(Resolution { active, walk });
    }
    match settings.default_toolchain() {
        Some((text, owner)) => {
            let mut resolution = from(text, Reason::Default(owner))?;
            resolution.walk = walk;
            Ok(resolution)
        }
        None => Err(Error::NoToolchain),
    }
}

/// The directory for a relative path in a name from the command line, the
/// environment, the default or `leanpkg.toml`. elan uses `.`, so the path
/// of the toolchain is `./name`. If zan runs for another directory, for
/// example with `-C`, the base is that directory.
pub(crate) fn command_line_base(cwd: &Path) -> PathBuf {
    if std::env::current_dir().is_ok_and(|here| here == cwd) {
        PathBuf::from(".")
    } else {
        cwd.to_path_buf()
    }
}

/// The directory walk, step 3 of the order. `base` is the directory for a
/// relative path in `leanpkg.toml`.
fn walk_up(
    cwd: &Path,
    base: &Path,
    dirs: &Dirs,
    settings: &Settings,
    walk: &mut Vec<Check>,
) -> Result<Option<Active>, Error> {
    let start = canonical_dir(cwd);
    let toolchain_dirs: Vec<(PathBuf, Source)> = [
        Some((dirs.toolchains(), Source::Zan)),
        dirs.elan_toolchains().map(|d| (d, Source::Elan)),
    ]
    .into_iter()
    .flatten()
    .filter_map(|(d, source)| fs::canonicalize(&d).ok().map(|d| (simplify(d), source)))
    .collect();

    let mut dir = Some(start.as_path());
    while let Some(d) = dir {
        let mut check = Check {
            dir: d.to_path_buf(),
            ..Check::default()
        };

        if let Some((text, owner)) = directory_override(settings, d) {
            check.override_name = Some((text.to_owned(), owner));
            walk.push(check);
            let reason = Reason::Override {
                dir: d.to_path_buf(),
                owner,
            };
            // elan reads its overrides as written, with no lookup: see
            // `zan_version::parse_resolved`.
            if owner == Owner::Elan {
                return resolved(text, reason).map(Some);
            }
            return named(text, d, dirs, reason).map(Some);
        }

        let file = d.join("lean-toolchain");
        if file.is_file() {
            let line = read_toolchain_file(&file)?;
            check.toolchain_file = Some(line.clone());
            walk.push(check);
            let name = parse_in(&line, d, dirs).map_err(|e| Error::ToolchainFile {
                path: file.clone(),
                line: line.clone(),
                error: name_error(e),
            })?;
            return Ok(Some(Active {
                text: line,
                name,
                reason: Reason::ToolchainFile(file),
            }));
        }

        let file = d.join("leanpkg.toml");
        if file.is_file()
            && let Some(text) = read_leanpkg(&file)?
        {
            check.leanpkg_file = Some(text.clone());
            walk.push(check);
            return named(&text, base, dirs, Reason::LeanpkgFile(file)).map(Some);
        }

        let parent = d.parent();
        if let Some(parent) = parent
            && let Some((_, source)) = toolchain_dirs.iter().find(|(t, _)| t == parent)
            && let Some(dir_name) = d.file_name().and_then(|n| n.to_str())
        {
            check.toolchain_dir = true;
            walk.push(check);
            let reason = Reason::InToolchainDirectory(d.to_path_buf());
            return match source {
                Source::Zan => {
                    let text = Receipt::read(d)
                        .ok()
                        .flatten()
                        .map_or_else(|| zan_version::from_dir_name(dir_name), |r| r.name);
                    named(&text, d, dirs, reason)
                }
                // As elan's `ToolchainDesc::from_toolchain_dir`.
                Source::Elan | Source::Path => {
                    resolved(&zan_version::from_dir_name(dir_name), reason)
                }
            }
            .map(Some);
        }
        walk.push(check);
        dir = parent;
    }
    Ok(None)
}

fn named(text: &str, base: &Path, dirs: &Dirs, reason: Reason) -> Result<Active, Error> {
    let text = text.trim();
    Ok(Active {
        text: text.to_owned(),
        name: parse_in(text, base, dirs)?,
        reason,
    })
}

/// A name that elan wrote, read as elan reads it.
fn resolved(text: &str, reason: Reason) -> Result<Active, Error> {
    Ok(Active {
        text: text.to_owned(),
        name: zan_version::parse_resolved(text).map_err(Error::Name)?,
        reason,
    })
}

/// The override for a canonical directory. The key is the directory as a
/// string, as elan's `path_to_key` makes it.
fn directory_override<'a>(settings: &'a Settings, dir: &Path) -> Option<(&'a str, Owner)> {
    let key = dir.to_str()?;
    if let Some(found) = settings.directory_override(key) {
        return Some(found);
    }
    // elan on Windows keeps the `\\?\` prefix of `fs::canonicalize`.
    if cfg!(windows) {
        return settings.directory_override(&format!(r"\\?\{key}"));
    }
    None
}

/// The first line of a `lean-toolchain` file, trimmed. An empty file is an
/// error, as in elan.
fn read_toolchain_file(path: &Path) -> Result<String, Error> {
    let bytes = fs::read(path).map_err(Error::io("read", path))?;
    let invalid = |line: String| Error::ToolchainFile {
        path: path.to_path_buf(),
        line,
        error: None,
    };
    let text = String::from_utf8(bytes)
        .map_err(|e| invalid(String::from_utf8_lossy(e.as_bytes()).into_owned()))?;
    match text.lines().next() {
        Some(line) => Ok(line.trim().to_owned()),
        None => Err(invalid(String::new())),
    }
}

/// `package.lean_version` in a `leanpkg.toml` file. A file with no such key
/// gives `None`, and the walk goes on.
fn read_leanpkg(path: &Path) -> Result<Option<String>, Error> {
    let invalid = |message: String| Error::Leanpkg {
        path: path.to_path_buf(),
        message,
    };
    let text = fs::read_to_string(path).map_err(|e| match e.kind() {
        io::ErrorKind::InvalidData => invalid("the file is not UTF-8".to_owned()),
        _ => Error::io("read", path)(e),
    })?;
    let doc = text
        .parse::<DocumentMut>()
        .map_err(|e| invalid(e.message().to_owned()))?;
    let Some(value) = doc
        .get("package")
        .and_then(|p| p.as_table_like())
        .and_then(|p| p.get("lean_version"))
    else {
        return Ok(None);
    };
    match value.as_str() {
        Some(s) => Ok(Some(s.to_owned())),
        None => Err(invalid(format!(
            "`package.lean_version` is a {}, not a string",
            value.type_name()
        ))),
    }
}

fn name_error(error: Error) -> Option<zan_version::NameError> {
    match error {
        Error::Name(e) => Some(e),
        _ => None,
    }
}

/// Find the directory of a toolchain on this machine.
///
/// A release is in the store of zan, or else in the toolchains of elan. A
/// linked toolchain is in the toolchains of elan. A path is its own
/// directory. The directory must have `bin/lean`. A channel is never
/// installed: resolve it first.
pub fn locate(dirs: &Dirs, name: &ToolchainName) -> Option<(PathBuf, Source)> {
    match name {
        ToolchainName::Remote(remote) => {
            if remote.channel.is_some() {
                return None;
            }
            let dir_name = remote.dir_name();
            let zan = dirs.toolchains().join(&dir_name);
            if has_lean(&zan) {
                return Some((zan, Source::Zan));
            }
            dirs.elan_toolchain(&dir_name).map(|p| (p, Source::Elan))
        }
        ToolchainName::Local(local) => dirs.elan_toolchain(local).map(|p| (p, Source::Elan)),
        ToolchainName::Path(path) => has_lean(path).then(|| (path.clone(), Source::Path)),
    }
}

/// Make a directory canonical, as elan does before the walk. If that fails,
/// for example because the directory was removed, the path stays as it is.
pub fn canonical_dir(dir: &Path) -> PathBuf {
    fs::canonicalize(dir).map_or_else(|_| dir.to_path_buf(), simplify)
}

/// On Windows, remove the `\\?\` prefix of a path with a drive letter, as
/// the `dunce` crate does. Other paths do not change.
pub(crate) fn simplify(path: PathBuf) -> PathBuf {
    if cfg!(windows)
        && let Some(rest) = path.to_str().and_then(|s| s.strip_prefix(r"\\?\"))
        && rest.as_bytes().get(1) == Some(&b':')
        && rest.as_bytes()[0].is_ascii_alphabetic()
        && rest.len() < 260
    {
        return PathBuf::from(rest);
    }
    path
}
