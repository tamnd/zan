//! `zan export nix`: write `zan.nix`, which builds the project with Nix.
//!
//! A build with Nix has no network. Only a download can use it, and Nix
//! must know the SHA-256 of each download before. So the file has these
//! pins:
//! - the archive of the Lean toolchain for each system, from the catalogue;
//! - the archive of zan for each system, from its release;
//! - one directory with the packages and the build files of Mathlib.
//!
//! No server has this directory. In Nix, `zan export nix --deps DIR` makes
//! it from the project, and zan computes its hash here from the same
//! [`Deps`], so both have the same bytes. The directory has:
//! - `packages/`, the copies of `zan vendor`. The build puts them into
//!   [`PACKAGES_DIR`];
//! - `package-overrides.json`, so that Lake and zan use these copies;
//! - `mathlib/`, the `.ltar` files that the build of Mathlib needs.
//!
//! All that changes with the project is in the `pins` of the file, so
//! `--check` compares only these.

mod nar;

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fmt::Write as _;
use std::fs;
use std::io;
use std::path::{Component, Path};

use zan_catalogue::Platform;
use zan_cli::args::{ExportNixArgs, GlobalArgs};
use zan_errors::{Code, Diagnostic};
use zan_fetch::Sha256;
use zan_manifest::{Manifest, Source};
use zan_output::{Event, format};
use zan_pack::zan_target;
use zan_self::Version;
use zan_toolchain::{Settings, Target};

use self::nar::Node;
use crate::Output;
use crate::active;
use crate::cache_get::depends_on_mathlib;
use crate::pack::Archives;
use crate::sync;
use crate::toolchain::Context;
use crate::update;
use crate::vendor::{self, io_error};

/// The file, with a place for each part that zan fills in.
const TEMPLATE: &str = include_str!("export/zan.nix");

/// The directory of the packages in the project that Nix builds.
const PACKAGES_DIR: &str = ".lake/nix";

/// The systems of Nix that Lean has builds for.
const SYSTEMS: [(&str, Platform); 4] = [
    ("aarch64-darwin", Platform::DarwinAarch64),
    ("aarch64-linux", Platform::LinuxAarch64),
    ("x86_64-darwin", Platform::Darwin),
    ("x86_64-linux", Platform::Linux),
];

/// The start and the end of the two parts of the file that zan reads.
const PINS: &str = "\n  pins = {\n";
const RELEASE: &str = "\n  zanRelease = {\n";
const END: &str = "\n  };\n";

/// `zan export nix`.
pub(crate) fn nix(
    args: &ExportNixArgs,
    global: &GlobalArgs,
    out: &Output,
) -> Result<(), Diagnostic> {
    if cfg!(windows) {
        return Err(Diagnostic::new(
            Code::NoPlatformBuild,
            "zan export nix does not work on Windows, and Nix does not either",
        )
        .hint("Run the same command in WSL, on Linux or on macOS"));
    }
    let cwd = Context::new(global)?.cwd;
    let (cx, found) = sync::workspace(global)?;
    let ws = found.dir.as_path();
    let up = steps_up(ws, &cwd.join(&args.out))?;
    let _lock = update::lock_workspace(ws, out)?;
    update::recover(ws, global, out)?;
    let manifest = vendor::manifest(ws, global, out)?;
    inside(&manifest)?;

    let result = export(args, &cwd, (&cx, ws), &manifest, &up, global, out);
    // The staging directory has the copies of all packages.
    result.and(vendor::clear_staging(ws))
}

fn export(
    args: &ExportNixArgs,
    cwd: &Path,
    (cx, ws): (&Context, &Path),
    manifest: &Manifest,
    up: &str,
    global: &GlobalArgs,
    out: &Output,
) -> Result<(), Diagnostic> {
    let deps = Deps::find((cx, ws), manifest, global, out)?;
    if let Some(dir) = &args.deps {
        return write_deps(deps.node, &cwd.join(dir));
    }
    let toolchain = targets(cx, global)?;
    let pins = pins(&toolchain, &project_name(manifest), &deps)?;
    let file = cwd.join(&args.out);
    let shown = args.out.display();
    let old = match fs::read_to_string(&file) {
        // Git on Windows can change the ends of the lines.
        Ok(text) => Some(text.replace("\r\n", "\n")),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => return Err(io_error("read", &file)(e)),
    };
    let current = old.as_deref().and_then(|old| part(old, PINS)) == Some(pins.as_str());
    let name = &toolchain[0].1.name;
    let event = Event::new("export.done", out.elapsed_ms())
        .field("file", file.to_string_lossy().into_owned())
        .field("toolchain", name.to_string())
        .field("packages", deps.packages)
        .field("mathlib_files", deps.archives)
        .field("current", current);
    if args.check {
        out.event(&event);
        if current {
            out.summary(&format!("{shown} is current"));
            return Ok(());
        }
        let what = if old.is_some() {
            "is old"
        } else {
            "does not exist"
        };
        return Err(
            Diagnostic::new(Code::ManifestOutOfDate, format!("{shown} {what}"))
                .hint("Run `zan export nix` to write it"),
        );
    }
    if let Some(old) = &old
        && part(old, PINS).is_none()
    {
        return Err(Diagnostic::new(
            Code::SettingInvalid,
            format!("`{shown}` exists already, and it is not a file of `zan export nix`"),
        )
        .hint("Give another name with `--out FILE`"));
    }
    let release = release(cx, old.as_deref(), global)?;
    let text = TEMPLATE
        .replace("@UP@", up)
        .replace("@PINS@", &format!("{pins}\n"))
        .replace("@ZAN@", &format!("{release}\n"));
    if old.as_deref() != Some(text.as_str()) {
        zan_fs::write_atomic(&file, text.as_bytes())
            .map_err(|e| io_error("write", &file)(io::Error::new(e.kind(), e.to_string())))?;
    }
    out.event(&event);
    let mathlib = if deps.archives > 0 {
        let files = format::count(deps.archives, "build file", "build files");
        format!(" and {files} of Mathlib")
    } else {
        String::new()
    };
    out.summary(&format!(
        "Wrote {shown} for {name}, with {}{mathlib}",
        format::count(deps.packages, "package", "packages")
    ));
    out.summary(&format!(
        "To build the project with Nix, run `nix-build {shown}`"
    ));
    Ok(())
}

/// The way from the directory of `file` to the project `ws`, for the end of
/// a path in Nix: empty, `/..`, `/../..` and so on.
fn steps_up(ws: &Path, file: &Path) -> Result<String, Diagnostic> {
    let resolve = |dir: &Path| zan_workspace::canonical(dir).ok();
    let dir = file.parent().and_then(resolve);
    let depth = dir.zip(resolve(ws)).and_then(|(dir, ws)| {
        let rel = dir.strip_prefix(&ws).ok()?;
        let parts = rel.components();
        Some(parts.filter(|p| matches!(p, Component::Normal(_))).count())
    });
    depth.map(|depth| "/..".repeat(depth)).ok_or_else(|| {
        Diagnostic::new(
            Code::SettingInvalid,
            format!("zan cannot write `{}`", file.display()),
        )
        .hint("Give a file in a directory of the project that exists")
    })
}

/// Nix copies only the directory of the project, so each package from a
/// local directory must be in it.
fn inside(manifest: &Manifest) -> Result<(), Diagnostic> {
    for entry in &manifest.packages {
        if let Source::Path { dir, .. } = &entry.source {
            let rel = zan_resolver::path::normalize(dir);
            if Path::new(dir).is_absolute() || rel.split('/').next() == Some("..") {
                return Err(Diagnostic::new(
                    Code::SettingInvalid,
                    format!(
                        "the package {} is in `{dir}`, and Nix copies only the directory of the project",
                        entry.name.to_string_unescaped()
                    ),
                )
                .hint("Move the package into the project, or require it from its Git repository"));
            }
        }
    }
    Ok(())
}

/// The name of the project, with only the characters that Nix allows.
fn project_name(manifest: &Manifest) -> String {
    let name: String = manifest
        .name
        .to_string_unescaped()
        .chars()
        .map(|c| match c {
            'a'..='z' | 'A'..='Z' | '0'..='9' | '-' | '_' => c,
            _ => '-',
        })
        .collect();
    let name = name.trim_matches('-');
    if name.is_empty() {
        "lean-project".to_owned()
    } else {
        name.to_owned()
    }
}

/// What Nix downloads in one step.
struct Deps {
    /// `None` if the project needs nothing.
    node: Option<Node>,
    packages: u64,
    /// The number of build files of Mathlib.
    archives: u64,
    /// Keeps `zan gc` from the build files.
    _archives: Option<Archives>,
}

impl Deps {
    fn find(
        (cx, ws): (&Context, &Path),
        manifest: &Manifest,
        global: &GlobalArgs,
        out: &Output,
    ) -> Result<Self, Diagnostic> {
        let archives = if depends_on_mathlib(ws) {
            Some(Archives::find(ws, &cx.dirs.cache, out)?)
        } else {
            None
        };
        let git = |e: &&zan_manifest::PackageEntry| matches!(e.source, Source::Git { .. });
        let packages = manifest.packages.iter().filter(git).count() as u64;
        let mut entries = BTreeMap::new();
        if packages > 0 {
            let copies = vendor::export((cx, ws), manifest, PACKAGES_DIR, global, out)?;
            let mut dirs: BTreeMap<OsString, Node> = BTreeMap::new();
            for entry in fs::read_dir(&copies.copies).map_err(io_error("read", &copies.copies))? {
                let entry = entry.map_err(io_error("read", &copies.copies))?;
                dirs.insert(entry.file_name(), Node::Path(entry.path()));
            }
            dirs.insert(vendor::RECORD.into(), Node::Text(copies.record));
            entries.insert("packages".into(), Node::Dir(dirs));
            entries.insert(
                "package-overrides.json".into(),
                Node::Text(copies.overrides),
            );
        }
        let mut count = 0;
        if let Some(archives) = &archives {
            count = archives.files.len() as u64;
            let files = archives.files.keys().map(|&hash| {
                let name = zan_cache_mathlib::hash::ltar_name(hash);
                let file = archives.dir.join(&name);
                (name.into(), Node::Path(file))
            });
            entries.insert("mathlib".into(), Node::Dir(files.collect()));
        }
        Ok(Self {
            node: (!entries.is_empty()).then_some(Node::Dir(entries)),
            packages,
            archives: count,
            _archives: archives,
        })
    }
}

/// Write the files of [`Deps`] into the new directory `dir`.
fn write_deps(node: Option<Node>, dir: &Path) -> Result<(), Diagnostic> {
    fs::create_dir(dir).map_err(io_error("create", dir))?;
    if let Some(Node::Dir(entries)) = node {
        for (name, node) in entries {
            write_node(node, &dir.join(name))?;
        }
    }
    Ok(())
}

fn write_node(node: Node, to: &Path) -> Result<(), Diagnostic> {
    match node {
        Node::Dir(entries) => {
            fs::create_dir(to).map_err(io_error("create", to))?;
            entries
                .into_iter()
                .try_for_each(|(name, node)| write_node(node, &to.join(name)))
        }
        Node::Text(text) => fs::write(to, text).map_err(io_error("write", to)),
        // A directory is a copy that zan made for this.
        Node::Path(from) if from.is_dir() => {
            zan_fs::rename(&from, to).map_err(io_error("write", to))
        }
        Node::Path(from) => fs::copy(&from, to).map(drop).map_err(io_error("write", to)),
    }
}

/// The archive of the toolchain for each system. The list is not empty.
fn targets(
    cx: &Context,
    global: &GlobalArgs,
) -> Result<Vec<(&'static str, Target<'static>)>, Diagnostic> {
    let settings = Settings::load(&cx.dirs).map_err(|e| e.to_diagnostic())?;
    let name = active::find(cx, global.toolchain.as_deref(), &settings)?
        .name
        .to_string();
    zan_workspace::lake_version(Some(&name))?;
    let mut targets = Vec::new();
    let mut error = None;
    for (system, platform) in SYSTEMS {
        match zan_toolchain::resolve(&name, &cx.cwd, cx.catalogue(), platform) {
            Ok(target) => targets.push((system, target)),
            Err(e) => error = Some(e),
        }
    }
    match error {
        Some(e) if targets.is_empty() => Err(e
            .to_diagnostic()
            .detail("Nix can only get a toolchain that is in the catalogue of zan")),
        _ => Ok(targets),
    }
}

/// The text of `pins`, with no line feed at the end.
fn pins(toolchain: &[(&str, Target<'_>)], name: &str, deps: &Deps) -> Result<String, Diagnostic> {
    let hash = match &deps.node {
        Some(node) => {
            let hash = nar::hash(node).map_err(|e| {
                Diagnostic::new(Code::of_io(&e), "cannot read a file of the packages")
                    .cause(e.to_string())
            })?;
            string(&hash.to_string())
        }
        None => "null".to_owned(),
    };
    let first = &toolchain[0].1;
    let files: Vec<(&str, String, Sha256)> = toolchain
        .iter()
        .map(|(system, t)| (*system, t.url.clone(), Sha256(t.sha256)))
        .collect();
    let mut text = String::new();
    let _ = write!(
        text,
        "    name = {};\n    toolchain = {{\n      name = {};\n      directory = {};\n      files = {{\n{}      }};\n    }};\n    # The hash of the packages and of the build files of Mathlib.\n    deps = {hash};\n    mathlib = {};",
        string(name),
        string(&first.name.to_string()),
        string(&first.dir_name()),
        fetches("        ", &files),
        deps.archives > 0,
    );
    Ok(text)
}

/// The text of `zanRelease`, with no line feed at the end. A file of the
/// same version has it already, and then zan needs no network.
fn release(cx: &Context, old: Option<&str>, global: &GlobalArgs) -> Result<String, Diagnostic> {
    let version = Version::current();
    let first = format!("    version = {};\n", string(&version.to_string()));
    if let Some(text) = old.and_then(|old| part(old, RELEASE))
        && text.starts_with(&first)
    {
        return Ok(text.to_owned());
    }
    let home = match &cx.home {
        Some(home) => home.clone(),
        None => zan_self::zan_home(|name| std::env::var_os(name)).map_err(|e| e.to_diagnostic())?,
    };
    let source = crate::selfcmd::release_source(&home);
    let client = crate::net::client(global)?;
    let mirrors = &client.config().mirrors;
    if let Some(e) = crate::selfcmd::mirror_error("zan export nix", mirrors, &source) {
        return Err(e);
    }
    let mut files = Vec::new();
    for (system, platform) in SYSTEMS {
        let target = zan_target(platform);
        let sha256 = source
            .checksum(&client, &version, target)
            .map_err(|e| e.to_diagnostic())?;
        let url = source.file_url(&version, &zan_self::archive_name(target));
        files.push((system, url, sha256));
    }
    Ok(format!(
        "{first}    files = {{\n{}    }};",
        fetches("      ", &files)
    ))
}

/// The arguments of `fetchurl` for each system.
fn fetches(indent: &str, files: &[(&str, String, Sha256)]) -> String {
    let mut text = String::new();
    for (system, url, sha256) in files {
        let _ = write!(
            text,
            "{indent}{system} = {{\n{indent}  url = {};\n{indent}  sha256 = \"{sha256}\";\n{indent}}};\n",
            string(url)
        );
    }
    text
}

/// The lines between `start` and [`END`].
fn part<'a>(text: &'a str, start: &str) -> Option<&'a str> {
    let (_, rest) = text.split_once(start)?;
    Some(rest.split_once(END)?.0)
}

/// A string of Nix.
fn string(text: &str) -> String {
    let mut quoted = String::from("\"");
    for c in text.chars() {
        if matches!(c, '"' | '\\' | '$') {
            quoted.push('\\');
        }
        quoted.push(c);
    }
    quoted.push('"');
    quoted
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_string_of_nix_has_no_code() {
        assert_eq!(string("a/b:v1"), r#""a/b:v1""#);
        assert_eq!(string(r#"${x}"\"#), r#""\${x}\"\\""#);
    }

    #[test]
    fn each_part_of_the_file_comes_back() {
        let text = TEMPLATE
            .replace("@PINS@", "    a = {\n    };\n")
            .replace("@ZAN@", "    version = \"1\";\n");
        assert_eq!(part(&text, PINS), Some("    a = {\n    };"));
        assert_eq!(part(&text, RELEASE), Some("    version = \"1\";"));
        assert_eq!(part("{ }", PINS), None);
    }

    #[test]
    fn a_name_has_only_characters_of_nix() {
        let name = |name: &str| {
            let text = format!(r#"{{"version": "1.2.0", "name": "{name}", "packages": []}}"#);
            project_name(&zan_manifest::parse_str(&text).unwrap())
        };
        assert_eq!(name("«my-app_2»"), "my-app_2");
        assert_eq!(name("«a b»"), "a-b");
        assert_eq!(name("«é»"), "lean-project");
    }
}
