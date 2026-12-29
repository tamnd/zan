//! One directory of packages for many projects: `ZAN_SHARED_PACKAGES`.
//!
//! A container image or a server has one prepared project with Mathlib, and
//! the variable names its directory. Each other project then builds with
//! the packages in that directory and has no clones of its own. The
//! directory can be read-only.
//!
//! Lake reads [`OVERRIDES_FILE`] each time it loads a project. zan writes a
//! `path` entry with an absolute directory for each shared package, so
//! `lake` itself also uses them. The key [`MARK`] in an entry says that it
//! is from zan, and Lake ignores it. The manifest keeps its pins.
//!
//! A project uses all packages that it has in common with the directory, or
//! none. Mathlib that is built for one commit of Batteries does not fit
//! another commit, and Lake would then build it again, in a directory that
//! can be read-only. So the toolchain and the commit of each of these
//! packages must be the same. zan checks this again before each build,
//! because the user can change a pin.

use std::collections::BTreeSet;
use std::env;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use serde_json::Value;
use zan_errors::{Code, Diagnostic};
use zan_manifest::{DEFAULT_MANIFEST_FILE, Manifest, OVERRIDES_FILE, PackageEntry, Source};
use zan_output::format;
use zan_resolver::Step;
use zan_resolver::path::{join, normalize};
use zan_workspace::DEFAULT_PACKAGES_DIR;

use crate::Output;
use crate::lock::{clone_head, read_manifest, read_toolchain};
use crate::vendor::{entry_json, native, packages_text, write};

/// The variable with the directory. The empty value turns the shared
/// packages off for a project that uses them.
pub(crate) const VAR: &str = "ZAN_SHARED_PACKAGES";

/// The key of an entry of zan in [`OVERRIDES_FILE`]. The value is the
/// directory of the variable.
const MARK: &str = "zanShared";

/// The entries of [`OVERRIDES_FILE`], as zan reads them and as they are in
/// the file.
#[derive(Debug, Default)]
struct Overrides(Vec<(PackageEntry, Value)>);

impl Overrides {
    /// `None` if zan cannot read the file. Lake then says what is wrong.
    fn read(ws: &Path) -> Option<Self> {
        let Some((bytes, manifest)) = read_manifest(ws, OVERRIDES_FILE).ok()? else {
            return Some(Self::default());
        };
        let value: Value = serde_json::from_slice(&bytes).ok()?;
        let packages = manifest.packages.into_iter().enumerate();
        let entries = packages.map(|(i, entry)| (entry, value["packages"][i].clone()));
        Some(Self(entries.collect()))
    }

    /// The directory in the entries of zan, or `None` if there are none.
    fn dir(&self) -> Option<&str> {
        self.0.iter().find_map(|(_, value)| mark(value))
    }

    /// The entries that are not from here.
    fn others(&self) -> impl Iterator<Item = &(PackageEntry, Value)> {
        self.0.iter().filter(|(_, value)| mark(value).is_none())
    }
}

/// The directory of the shared packages, if the entry `value` of
/// [`OVERRIDES_FILE`] is from here.
pub(crate) fn mark(value: &Value) -> Option<&str> {
    value[MARK].as_str()
}

/// Whether the project can use the shared packages.
enum Fit {
    /// The new entry of each package.
    Yes(Vec<(String, Value)>),
    /// The reason, if the user must know it.
    No(Option<String>),
}

/// The name of the directory of a package.
fn name(entry: &PackageEntry) -> String {
    entry.name.to_string_unescaped()
}

/// Bring the entries of zan in [`OVERRIDES_FILE`] up to date before a
/// command uses the packages of the project `ws`. This does nothing if the
/// variable is not set and the project has no overrides.
pub(crate) fn refresh(ws: &Path, out: &Output) -> Result<(), Diagnostic> {
    if env::var_os(VAR).is_none() && !ws.join(OVERRIDES_FILE).exists() {
        return Ok(());
    }
    let Ok(Some((_, manifest))) = read_manifest(ws, DEFAULT_MANIFEST_FILE) else {
        return Ok(());
    };
    apply(ws, &manifest, read_toolchain(ws).as_deref(), out).map(|_| ())
}

/// The part of `steps` that is left when the project uses the shared
/// packages: zan makes no clone of these. `manifest` and `toolchain` are
/// the new ones of the project.
pub(crate) fn steps_left(
    ws: &Path,
    manifest: &Manifest,
    toolchain: &str,
    steps: &[Step],
    out: &Output,
) -> Result<Vec<Step>, Diagnostic> {
    let shared = apply(ws, manifest, Some(toolchain), out)?;
    let packages_dir = packages_dir(manifest);
    let dirs: BTreeSet<String> = shared.iter().map(|n| join(&packages_dir, n)).collect();
    let left = |step: &&Step| match step {
        Step::Checkout { dir, .. } => !dirs.contains(&normalize(dir)),
        _ => true,
    };
    Ok(steps.iter().filter(left).cloned().collect())
}

/// Write the entries for a project with this manifest and this toolchain.
/// Gives the names of the packages that it takes from the shared directory.
fn apply(
    ws: &Path,
    manifest: &Manifest,
    toolchain: Option<&str>,
    out: &Output,
) -> Result<BTreeSet<String>, Diagnostic> {
    let given = env::var_os(VAR).map(PathBuf::from);
    let Some(overrides) = Overrides::read(ws) else {
        return Ok(BTreeSet::new());
    };
    let old = overrides.dir().map(PathBuf::from);
    let dir = match &given {
        Some(dir) if dir.as_os_str().is_empty() => None,
        Some(dir) => {
            check_dir(dir)?;
            Some(dir)
        }
        None => old.as_ref(),
    };
    let fit = match dir {
        Some(dir) => fit(ws, dir, manifest, toolchain, &overrides),
        None => Fit::No(None),
    };
    let entries = match fit {
        Fit::Yes(entries) => entries,
        Fit::No(why) => {
            if let (Some(why), Some(dir)) = (why, dir)
                && (old.is_some() || !has_clones(ws, manifest, false))
            {
                note(
                    format!("zan does not use the packages in {}: {why}", dir.display()),
                    out,
                );
            }
            Vec::new()
        }
    };
    if entries.is_empty() && old.is_none() {
        return Ok(BTreeSet::new());
    }
    let others = overrides.others().map(|(_, value)| value.clone());
    let packages: Vec<Value> = others
        .chain(entries.iter().map(|(_, value)| value.clone()))
        .collect();
    match write_entries(ws, &overrides, &packages) {
        Ok(written) => {
            if let Some(dir) = dir.filter(|_| written && !entries.is_empty()) {
                let count = format::count(entries.len() as u64, "package", "packages");
                note(format!("the build uses {count} in {}", dir.display()), out);
            }
            Ok(entries.into_iter().map(|(name, _)| name).collect())
        }
        // The project is read-only, and it does not need the entries.
        Err(_) if old.is_none() && has_clones(ws, manifest, true) => Ok(BTreeSet::new()),
        Err(e) => Err(e),
    }
}

/// Show `text`. A command can load the project more than one time, and it
/// says this only once.
fn note(text: String, out: &Output) {
    static FIRST: OnceLock<String> = OnceLock::new();
    if FIRST.get() != Some(&text) {
        out.note(&text);
        let _ = FIRST.set(text);
    }
}

/// Write `packages` to [`OVERRIDES_FILE`]. Gives `false` if they are there.
fn write_entries(ws: &Path, old: &Overrides, packages: &[Value]) -> Result<bool, Diagnostic> {
    if old.0.iter().map(|(_, value)| value).eq(packages) {
        return Ok(false);
    }
    let file = native(ws, OVERRIDES_FILE);
    if packages.is_empty() {
        zan_fs::clean_file(&file);
        return Ok(true);
    }
    write(&file, &packages_text("schemaVersion", packages)).map(|()| true)
}

/// Whether the project has a clone of each Git package. With `at_pin`, each
/// one must be at its pin.
fn has_clones(ws: &Path, manifest: &Manifest, at_pin: bool) -> bool {
    let packages_dir = native(ws, &packages_dir(manifest));
    manifest.packages.iter().all(|entry| {
        let Source::Git { rev, .. } = &entry.source else {
            return true;
        };
        let clone = packages_dir.join(name(entry));
        clone.is_dir() && (!at_pin || clone_head(&clone).as_ref() == Some(rev))
    })
}

/// The directory of the packages, with `/` between the parts.
pub(crate) fn packages_dir(manifest: &Manifest) -> String {
    let dir = manifest.packages_dir.as_deref();
    normalize(dir.unwrap_or(DEFAULT_PACKAGES_DIR))
}

/// The error if the directory of the variable is not one with packages.
fn check_dir(dir: &Path) -> Result<(), Diagnostic> {
    let why = if !dir.is_absolute() || dir.to_str().is_none() {
        "this is not an absolute path"
    } else if !dir.join(DEFAULT_MANIFEST_FILE).is_file() {
        "this directory has no lake-manifest.json"
    } else {
        return Ok(());
    };
    Err(Diagnostic::new(
        Code::SettingInvalid,
        format!("{VAR} is `{}`, and {why}", dir.display()),
    )
    .hint(format!(
        "Set {VAR} to the directory of a project with the packages, after `zan sync` there"
    )))
}

/// Compare the project `ws` with the shared packages in `dir`.
fn fit(
    ws: &Path,
    dir: &Path,
    manifest: &Manifest,
    toolchain: Option<&str>,
    overrides: &Overrides,
) -> Fit {
    let no = |why: String| Fit::No(Some(why));
    if zan_workspace::canonical(ws).ok() == zan_workspace::canonical(dir).ok() {
        return Fit::No(None);
    }
    let Ok(Some((_, shared))) = read_manifest(dir, DEFAULT_MANIFEST_FILE) else {
        return no("zan cannot read its lake-manifest.json".to_owned());
    };
    let common: Vec<(&PackageEntry, &PackageEntry)> = manifest
        .packages
        .iter()
        .filter_map(|ours| Some((ours, shared.packages.iter().find(|p| p.name == ours.name)?)))
        .collect();
    let mut own = common
        .iter()
        .filter(|(ours, _)| overrides.others().any(|(o, _)| o.name == ours.name));
    if let Some((entry, _)) = own.next() {
        // After `zan vendor`, each package has an entry.
        return Fit::No(
            (own.count() + 1 < common.len())
                .then(|| format!("{OVERRIDES_FILE} has another source for {}", name(entry))),
        );
    }
    if common.is_empty() {
        return Fit::No(None);
    }
    let theirs = read_toolchain(dir);
    if !same_toolchain(toolchain, theirs.as_deref()) {
        let shown = |toolchain: Option<&str>| toolchain.unwrap_or("no toolchain").to_owned();
        return no(format!(
            "they are built with {}, and the project has {}",
            shown(theirs.as_deref()),
            shown(toolchain)
        ));
    }
    let clones = native(dir, &packages_dir(&shared));
    let mut entries = Vec::new();
    for (ours, theirs) in common {
        let name = name(ours);
        let Source::Git { rev, sub_dir, .. } = &ours.source else {
            return no(format!("{name} is a local directory in the project"));
        };
        if !matches!(&theirs.source, Source::Git { rev: other, .. } if other == rev) {
            return no(format!("the project has another commit of {name}"));
        }
        let clone = clones.join(&name);
        if clone_head(&clone).as_ref() != Some(rev) {
            return no(format!("the clone of {name} there is not at its commit"));
        }
        let Some(clone) = clone.to_str() else {
            return no(format!("the path of {name} is not UTF-8"));
        };
        let mut path = clone.to_owned();
        if cfg!(windows) {
            path = path.replace('\\', "/");
        }
        if let Some(sub) = sub_dir {
            path = join(&path, sub);
        }
        let mut value = entry_json(&PackageEntry {
            source: Source::Path {
                dir: path,
                copy: false,
            },
            ..ours.clone()
        });
        value[MARK] = Value::from(dir.to_string_lossy());
        entries.push((name, value));
    }
    Fit::Yes(entries)
}

/// `v4.37.1` and `leanprover/lean4:v4.37.1` are the same toolchain.
fn same_toolchain(a: Option<&str>, b: Option<&str>) -> bool {
    let (Some(a), Some(b)) = (a.map(str::trim), b.map(str::trim)) else {
        return false;
    };
    let parse = |name| zan_toolchain::parse(name, Path::new("/")).ok();
    a == b || parse(a).is_some_and(|a| parse(b) == Some(a))
}

/// The packages of `built` that come from the shared directory and are at
/// the commit in `locked`. `built` is the manifest with the overrides.
pub(crate) fn current(ws: &Path, locked: &Manifest, built: &Manifest) -> Vec<PackageEntry> {
    let absolute = |entry: &PackageEntry| match &entry.source {
        Source::Path { dir, .. } => Path::new(dir).is_absolute(),
        Source::Git { .. } => false,
    };
    if !built.packages.iter().any(absolute) {
        return Vec::new();
    }
    let Some(overrides) = Overrides::read(ws) else {
        return Vec::new();
    };
    let at_pin = |raw: &PackageEntry, over: &PackageEntry| {
        let (Source::Git { rev, sub_dir, .. }, Source::Path { dir, .. }) =
            (&raw.source, &over.source)
        else {
            return false;
        };
        let clone = match sub_dir {
            Some(sub) => dir.strip_suffix(&format!("/{sub}")),
            None => Some(dir.as_str()),
        };
        clone.is_some_and(|clone| clone_head(Path::new(clone)).as_ref() == Some(rev))
    };
    let pairs = locked.packages.iter().zip(&built.packages);
    pairs
        .filter(|(raw, over)| absolute(over) && at_pin(raw, over))
        .filter(|(_, over)| {
            let entry = overrides.0.iter().rfind(|(o, _)| o.name == over.name);
            entry.is_some_and(|(_, value)| mark(value).is_some())
        })
        .map(|(_, over)| over.clone())
        .collect()
}

/// The error if a build of `ws` would not use the shared packages as they
/// are, for a command that changes nothing.
pub(crate) fn check(ws: &Path, locked: &Manifest, built: &Manifest) -> Option<Diagnostic> {
    let overrides = Overrides::read(ws)?;
    let dir = overrides.dir()?;
    let current = current(ws, locked, built);
    let old = built.packages.iter().any(|entry| {
        let mut entries = overrides.0.iter();
        let ours = entries.any(|(o, value)| o.name == entry.name && mark(value).is_some());
        ours && !current.contains(entry)
    });
    old.then(|| {
        Diagnostic::new(
            Code::ManifestOutOfDate,
            format!("the packages in {dir} are not at the commits of the manifest"),
        )
        .hint("Run `zan sync` to clone the packages")
    })
}

/// The Mathlib of the shared packages.
pub(crate) struct Mathlib {
    /// The directory of the variable.
    pub(crate) from: String,
    /// The directory of the package.
    dir: PathBuf,
}

impl Mathlib {
    /// The Mathlib that `ws` takes from the shared packages, if it does.
    ///
    /// Its build files belong to the project in the shared directory. zan
    /// does not get them for `ws`, because it possibly cannot write there,
    /// and other projects build with these files now.
    pub(crate) fn of(ws: &Path) -> Option<Self> {
        let overrides = Overrides::read(ws)?;
        overrides.0.iter().find_map(|(entry, value)| {
            let Source::Path { dir, .. } = &entry.source else {
                return None;
            };
            let from = mark(value).filter(|_| name(entry) == "mathlib")?;
            Some(Mathlib {
                from: from.to_owned(),
                dir: PathBuf::from(dir),
            })
        })
    }

    /// What is wrong if the package has no build files. A build would then
    /// compile Mathlib.
    pub(crate) fn not_built(&self) -> Option<Diagnostic> {
        let built = self.dir.join(".lake/build/lib").is_dir();
        (!built).then(|| {
            Diagnostic::new(
                Code::ArtifactMissing,
                format!("Mathlib in {} has no build files", self.from),
            )
            .hint(format!("Run `zan sync` in {}", self.from))
        })
    }
}

/// The directory of the shared packages that the project `ws` uses.
pub(crate) fn in_use(ws: &Path) -> Option<String> {
    Overrides::read(ws)?.dir().map(str::to_owned)
}
