//! `zan vendor`: copy the sources of the Git packages into a directory of
//! the project, and build from these copies.
//!
//! Lake reads [`OVERRIDES_FILE`] each time it loads a project, and an entry
//! there replaces the one of the manifest. zan writes a `path` entry for
//! each copy into this file. So the manifest keeps its pins, and `lake`
//! itself also builds from the copies.
//!
//! `DIR/zan-vendor.json`, the record, has the entry of the manifest for
//! each copy, and a checksum of its files. With it:
//! - a second run copies only the packages whose commit changed;
//! - zan never replaces or removes a copy that the user edited;
//! - a new clone of the project, where Git ignored `.lake`, gets its
//!   overrides back with no network;
//! - the other commands know that a `path` package is the unchanged commit
//!   of the manifest. The Mathlib cache has files only for that.
//!
//! zan makes each new copy in [`STAGING`] and renames it at the end. It
//! writes the record last. A run after a kill finds the copies that are in
//! place already by their checksum.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fmt::Write as _;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::process::ExitCode;

use serde_json::{Value, json};
use zan_cli::args::{GlobalArgs, VendorArgs};
use zan_errors::{Code, Diagnostic};
use zan_fetch::Sha256;
use zan_manifest::{DEFAULT_MANIFEST_FILE, Format, Manifest, OVERRIDES_FILE, PackageEntry, Source};
use zan_output::{Event, Mode, format};
use zan_resolver::Step;
use zan_resolver::path::{check_target, join};
use zan_workspace::Workspace;

use crate::Output;
use crate::lock::read_manifest;
use crate::sync::{self, and_list};
use crate::toolchain::{Context, open_store};
use crate::update::{self, LazyGit, Runner};

/// The record of the copies, in their directory.
pub(crate) const RECORD: &str = "zan-vendor.json";

/// The directory of the copies, if the user gives none.
const DEFAULT_DIR: &str = "vendor";

/// Where zan makes a copy before it renames it.
const STAGING: &str = ".lake/zan/vendor";

/// The format of the entries that zan writes. Each Lean version that zan
/// supports reads it.
const FORMAT: Format = Format::V1_2;

/// The first line of a file that Git LFS replaces.
const LFS: &[u8] = b"version https://git-lfs.github.com/spec/v1\n";

/// A copy in the record.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Copied {
    /// The entry of the manifest.
    entry: PackageEntry,
    /// The checksum of the files, see [`Files::read`].
    files: String,
}

/// The text of the record.
fn record_text(copies: &[Copied]) -> String {
    let mut copies: Vec<&Copied> = copies.iter().collect();
    copies.sort_by_key(|c| name(&c.entry));
    let packages: Vec<Value> = copies
        .into_iter()
        .map(|copy| {
            let mut value = entry_json(&copy.entry);
            value["files"] = json!(copy.files);
            value
        })
        .collect();
    packages_text("version", &packages)
}

/// The files of a copy.
#[derive(Debug, PartialEq, Eq)]
struct Files {
    checksum: String,
    /// A file that Git LFS did not replace.
    lfs: Option<String>,
}

/// The commit of a Git package, or `None` for a path package.
fn commit(entry: &PackageEntry) -> Option<&str> {
    match &entry.source {
        Source::Git { rev, .. } => Some(rev),
        Source::Path { .. } => None,
    }
}

/// The name of a package, which is also the name of its directory.
fn name(entry: &PackageEntry) -> String {
    entry.name.to_string_unescaped()
}

/// The directory `rel` of `ws`. `rel` has `/` on each system.
pub(crate) fn native(ws: &Path, rel: &str) -> PathBuf {
    rel.split('/')
        .filter(|part| !part.is_empty())
        .fold(ws.to_path_buf(), |dir, part| dir.join(part))
}

pub(crate) fn io_error(op: &str, path: &Path) -> impl FnOnce(io::Error) -> Diagnostic {
    let text = format!("cannot {op} `{}`", path.display());
    move |e| Diagnostic::new(Code::of_io(&e), text).cause(e.to_string())
}

pub(crate) fn write(path: &Path, text: &str) -> Result<(), Diagnostic> {
    zan_fs::write_atomic(path, text.as_bytes())
        .map_err(|e| io_error("write", path)(io::Error::new(e.kind(), e.to_string())))
}

/// `zan vendor`.
pub(crate) fn run(args: &VendorArgs, global: &GlobalArgs, out: &Output) -> ExitCode {
    out.finish(vendor(args, global, out))
}

fn vendor(args: &VendorArgs, global: &GlobalArgs, out: &Output) -> Result<(), Diagnostic> {
    let cwd = Context::new(global)?.cwd;
    let (cx, found) = sync::workspace(global)?;
    let ws = found.dir.as_path();
    let _lock = if args.check {
        None
    } else {
        let lock = update::lock_workspace(ws, out)?;
        update::recover(ws, global, out)?;
        Some(lock)
    };
    let manifest = manifest(ws, global, out)?;
    let overrides = read_manifest(ws, OVERRIDES_FILE)?.map(|(_, m)| m);
    let old_dir = overrides.iter().flat_map(|m| &m.packages).find_map(|e| {
        let Source::Path { dir, .. } = &e.source else {
            return None;
        };
        record_dir(ws, dir)
    });
    let dir = match &args.dir {
        Some(dir) => directory(ws, &cwd, dir)?,
        None => old_dir.clone().unwrap_or_else(|| DEFAULT_DIR.to_owned()),
    };
    let place = Place {
        ws,
        manifest: &manifest,
        record: read_record(ws, &dir)?,
        dir,
    };
    if place.wanted().next().is_none() && place.record.is_none() {
        out.done(&place.done_event(&Done::default(), out));
        out.summary("The project has no Git packages, so there is nothing to copy");
        return Ok(());
    }
    place.check_names()?;
    if args.check {
        return place.check(out);
    }
    place.usable()?;
    let done = place.update(&cx, global, out)?;
    write_overrides(&place, out)?;
    if let Some(old) = old_dir.filter(|old| *old != place.dir) {
        out.note(&format!(
            "the build no longer uses `{old}`, so you can remove it"
        ));
    }
    place.last_line(&done, overrides.is_none(), out);
    Ok(())
}

/// The manifest of the project. It must match the lakefiles: a copy of an
/// old pin helps nobody. With `--frozen`, zan does not compare them.
pub(crate) fn manifest(
    ws: &Path,
    global: &GlobalArgs,
    out: &Output,
) -> Result<Manifest, Diagnostic> {
    let file = if global.frozen {
        DEFAULT_MANIFEST_FILE.to_owned()
    } else {
        let (file, differences) = crate::lock::differences(global, out)?;
        if let Some(first) = differences.first() {
            return Err(Diagnostic::new(
                Code::ManifestOutOfDate,
                format!("{file} does not match the lakefiles, so zan does not know what to copy"),
            )
            .detail(first.message())
            .hint("Run `zan lock`, then run the same command again"));
        }
        file
    };
    match read_manifest(ws, &file)? {
        Some((_, manifest)) => Ok(manifest),
        None => zan_manifest::parse_str(r#"{"version": "1.2.0", "packages": []}"#)
            .map_err(|e| e.to_diagnostic(&file)),
    }
}

/// The directory that the user gives, relative to the project `ws`, with
/// `/` on each system.
fn directory(ws: &Path, cwd: &Path, given: &Path) -> Result<String, Diagnostic> {
    let real = |dir: &Path| zan_workspace::canonical(dir).unwrap_or_else(|_| dir.to_path_buf());
    let mut dir = PathBuf::new();
    for part in real(cwd).join(given).components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                dir.pop();
            }
            part => dir.push(part),
        }
    }
    let root = real(ws);
    let inside = dir.strip_prefix(&root).ok().and_then(|rel| {
        let parts: Option<Vec<&str>> = rel.iter().map(|part| part.to_str()).collect();
        parts.filter(|parts| !matches!(parts.first(), None | Some(&(".lake" | ".git"))))
    });
    match inside {
        Some(parts) => Ok(parts.join("/")),
        None => Err(Diagnostic::new(
            Code::SettingInvalid,
            format!("zan cannot put the copies into `{}`", given.display()),
        )
        .hint("Give a directory inside the project that is not in `.lake`, for example `vendor`")),
    }
}

/// The record in the directory `dir` of `ws`.
fn read_record(ws: &Path, dir: &str) -> Result<Option<Vec<Copied>>, Diagnostic> {
    let file = join(dir, RECORD);
    let Some((bytes, manifest)) = read_manifest(ws, &file)? else {
        return Ok(None);
    };
    let value: Value = serde_json::from_slice(&bytes).unwrap_or_default();
    let packages = manifest.packages.into_iter().enumerate();
    let copies = packages.map(|(i, entry)| Copied {
        files: value["packages"][i]["files"]
            .as_str()
            .unwrap_or_default()
            .to_owned(),
        entry,
    });
    Ok(Some(copies.collect()))
}

/// The entry as JSON.
pub(crate) fn entry_json(entry: &PackageEntry) -> Value {
    serde_json::from_str(&entry.to_json(FORMAT).render()).unwrap_or_default()
}

/// The text of a JSON file with a list of packages.
pub(crate) fn packages_text(version_key: &str, packages: &[Value]) -> String {
    let value = json!({ version_key: FORMAT.version().to_string(), "packages": packages });
    format!("{value:#}\n")
}

/// The directory of the record for the package at the path `dir`: the
/// nearest one above it, in the project.
fn record_dir(ws: &Path, dir: &str) -> Option<String> {
    let dir = zan_resolver::path::normalize(dir);
    if dir.starts_with('/') || dir.starts_with("..") || Path::new(&dir).is_absolute() {
        return None;
    }
    let mut above = dir.as_str();
    while let Some((parent, _)) = above.rsplit_once('/') {
        if native(ws, parent).join(RECORD).is_file() {
            return Some(parent.to_owned());
        }
        above = parent;
    }
    None
}

/// What the overrides of a project take from the copies of `zan vendor` and
/// from the shared packages (see [`crate::shared`]).
#[derive(Debug, Default)]
pub(crate) struct Copies {
    /// The entries for the copies of the commit in the manifest.
    pub(crate) current: Vec<PackageEntry>,
    /// The names of the packages with a copy of another commit.
    old: Vec<String>,
}

/// The copies that Lake builds. `locked` is the manifest and `built` the
/// one with the overrides. zan does not read the files of the copies here.
pub(crate) fn copies(ws: &Path, locked: &Manifest, built: &Manifest) -> Copies {
    let mut records: BTreeMap<String, Vec<Copied>> = BTreeMap::new();
    let mut found = Copies {
        current: crate::shared::current(ws, locked, built),
        old: Vec::new(),
    };
    for (raw, over) in locked.packages.iter().zip(&built.packages) {
        let (Some(rev), Source::Path { dir, .. }) = (commit(raw), &over.source) else {
            continue;
        };
        let Some(dir) = record_dir(ws, dir) else {
            continue;
        };
        let record = records
            .entry(dir)
            .or_insert_with_key(|dir| read_record(ws, dir).ok().flatten().unwrap_or_default());
        match record.iter().find(|c| c.entry.name == raw.name) {
            Some(copy) if commit(&copy.entry) == Some(rev) => found.current.push(over.clone()),
            Some(_) => found.old.push(name(raw)),
            None => {}
        }
    }
    found
}

/// The manifest with the sources that Lake builds, but with the Git entry
/// for each copy of `zan vendor`. A copy has the files of its commit, so
/// the Mathlib cache has its build files. Any other local directory can
/// have other files.
pub(crate) fn pinned(ws: &Workspace) -> Option<Cow<'_, Manifest>> {
    let locked = ws.manifest.as_ref()?;
    let Some(built) = &ws.overridden else {
        return Some(Cow::Borrowed(locked));
    };
    let current = copies(&ws.dir, locked, built).current;
    if current.is_empty() {
        return Some(Cow::Borrowed(built));
    }
    let mut pinned = built.clone();
    for (entry, raw) in pinned.packages.iter_mut().zip(&locked.packages) {
        if current.contains(entry) {
            entry.clone_from(raw);
        }
    }
    Some(Cow::Owned(pinned))
}

/// `manifest` with the sources that Lake builds in `ws`, or `None` if it
/// has them already.
pub(crate) fn built(ws: &Path, manifest: &Manifest) -> Result<Option<Manifest>, Diagnostic> {
    Ok(read_manifest(ws, OVERRIDES_FILE)?
        .and_then(|(_, overrides)| manifest.with_overrides(&overrides)))
}

/// Warn about the copies that are not at the commit of the manifest: the
/// build takes them all the same.
pub(crate) fn warn_old(ws: &Path, locked: &Manifest, built: &Manifest, out: &Output) {
    let old = copies(ws, locked, built).old;
    if old.is_empty() {
        return;
    }
    let one = old.len() == 1;
    out.warn_diagnostic(
        &Diagnostic::new(
            Code::ManifestOutOfDate,
            format!(
                "the {} of {} {} not at the commit of the manifest, and the build uses {}",
                if one { "copy" } else { "copies" },
                and_list(&old),
                if one { "is" } else { "are" },
                if one { "it" } else { "them" },
            ),
        )
        .hint("Run `zan vendor` to update the copies"),
    );
}

/// Tell the user of a new clone of the project that it has copies, but no
/// overrides, because Git ignored `.lake`.
pub(crate) fn note_unused(ws: &Path, out: &Output) {
    if native(ws, DEFAULT_DIR).join(RECORD).is_file() && !ws.join(OVERRIDES_FILE).exists() {
        out.note(&format!(
            "`{DEFAULT_DIR}` has copies of the packages. Run `zan vendor` to build from them"
        ));
    }
}

impl Files {
    /// Read the files of the copy in `dir`. The checksum is the SHA-256 of
    /// a list with the SHA-256 and the path of each file. A line end of
    /// Windows counts as `\n`, because Git can change it. `.lake`, `.git`
    /// and `.DS_Store` do not count, and also not `NAME.hash` next to a
    /// file `NAME`: Lake writes it when that file is an input of a target.
    fn read(dir: &Path) -> Result<Files, Diagnostic> {
        let mut list = Vec::new();
        let mut dirs = vec![(dir.to_path_buf(), String::new())];
        let mut lfs = None;
        while let Some((dir, rel)) = dirs.pop() {
            let entries = fs::read_dir(&dir)
                .and_then(Iterator::collect::<io::Result<Vec<_>>>)
                .map_err(io_error("read", &dir))?;
            let names: BTreeSet<_> = entries.iter().map(fs::DirEntry::file_name).collect();
            for entry in entries {
                let file_name = entry.file_name();
                let file_name = file_name.to_string_lossy();
                if matches!(&*file_name, ".lake" | ".git" | ".DS_Store")
                    || file_name
                        .strip_suffix(".hash")
                        .is_some_and(|name| names.contains(OsStr::new(name)))
                {
                    continue;
                }
                let (file, rel) = (entry.path(), format!("{rel}{file_name}"));
                let kind = entry.file_type().map_err(io_error("read", &file))?;
                if kind.is_dir() {
                    dirs.push((file, format!("{rel}/")));
                    continue;
                }
                let bytes = if kind.is_symlink() {
                    let link = fs::read_link(&file).map_err(io_error("read", &file))?;
                    link.to_string_lossy().replace('\\', "/").into_bytes()
                } else {
                    fs::read(&file).map_err(io_error("read", &file))?
                };
                let bytes = with_line_feeds(&bytes);
                if bytes.starts_with(LFS) {
                    lfs = Some(rel.clone());
                }
                list.push((rel, Sha256::of(&bytes)));
            }
        }
        list.sort_by(|a, b| a.0.cmp(&b.0));
        let mut text = String::new();
        for (rel, sha) in &list {
            let _ = writeln!(text, "{sha} {rel}");
        }
        Ok(Files {
            checksum: Sha256::of(text.as_bytes()).to_string(),
            lfs,
        })
    }
}

/// `bytes` with `\n` in place of each `\r\n`.
fn with_line_feeds(bytes: &[u8]) -> Cow<'_, [u8]> {
    if !bytes.windows(2).any(|pair| pair == b"\r\n") {
        return Cow::Borrowed(bytes);
    }
    let mut text = Vec::with_capacity(bytes.len());
    for (i, &b) in bytes.iter().enumerate() {
        if b != b'\r' || bytes.get(i + 1) != Some(&b'\n') {
            text.push(b);
        }
    }
    Cow::Owned(text)
}

/// Remove [`STAGING`].
pub(crate) fn clear_staging(ws: &Path) -> Result<(), Diagnostic> {
    let staging = native(ws, STAGING);
    match zan_fs::remove_dir_all(&staging) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(io_error("remove", &staging)(e)),
        _ => Ok(()),
    }
}

/// Copies for a project in another place.
pub(crate) struct Export {
    /// The directory with the copies. [`clear_staging`] removes it.
    pub(crate) copies: PathBuf,
    /// The text of [`RECORD`], which belongs next to the copies.
    pub(crate) record: String,
    /// The text of [`OVERRIDES_FILE`].
    pub(crate) overrides: String,
}

/// Copy the Git packages of `manifest` for a project that has them in
/// `dir`. This changes nothing in the project but the staging directory.
pub(crate) fn export(
    (cx, ws): (&Context, &Path),
    manifest: &Manifest,
    dir: &str,
    global: &GlobalArgs,
    out: &Output,
) -> Result<Export, Diagnostic> {
    let place = Place {
        ws,
        manifest,
        record: None,
        dir: dir.to_owned(),
    };
    place.check_names()?;
    clear_staging(ws)?;
    let wanted: Vec<&PackageEntry> = place.wanted().collect();
    let made = place.stage(&wanted, cx, global, out)?;
    let entries = wanted.iter().map(|e| entry_json(&place.path_entry(e)));
    Ok(Export {
        copies: native(ws, STAGING).join("new"),
        record: record_text(&made),
        overrides: packages_text("schemaVersion", &entries.collect::<Vec<_>>()),
    })
}

/// The project and the directory of its copies.
struct Place<'a> {
    ws: &'a Path,
    manifest: &'a Manifest,
    /// The directory of the copies, relative to `ws`.
    dir: String,
    record: Option<Vec<Copied>>,
}

/// What [`Place::update`] did.
#[derive(Debug, Default)]
struct Done {
    /// The number of new copies.
    copied: usize,
    removed: usize,
}

impl Place<'_> {
    /// The Git packages of the manifest.
    fn wanted(&self) -> impl Iterator<Item = &PackageEntry> {
        let packages = self.manifest.packages.iter();
        packages.filter(|e| commit(e).is_some())
    }

    fn recorded(&self) -> &[Copied] {
        self.record.as_deref().unwrap_or_default()
    }

    fn rel(&self, name: &str) -> String {
        join(&self.dir, name)
    }

    fn at(&self, name: &str) -> PathBuf {
        native(self.ws, &self.rel(name))
    }

    /// Each name is a plain name of one directory. The manifest and the
    /// record can come from other people, and zan renames these directories.
    fn check_names(&self) -> Result<(), Diagnostic> {
        let recorded = self.recorded().iter().map(|c| &c.entry);
        for name in self.wanted().chain(recorded).map(name) {
            if name.contains('/') || check_target(&self.rel(&name), &self.dir).is_err() {
                return Err(Diagnostic::new(
                    Code::UnsafePackagePath,
                    format!("zan cannot make a directory with the name of the package `{name}`"),
                ));
            }
        }
        Ok(())
    }

    /// The directory has only what zan put there.
    fn usable(&self) -> Result<(), Diagnostic> {
        let packages_dir = self.manifest.packages_dir.as_deref();
        let same = packages_dir.is_some_and(|d| zan_resolver::path::normalize(d) == self.dir);
        let dir = native(self.ws, &self.dir);
        let why = if same {
            "it is the directory of the clones that Lake makes"
        } else if self.record.is_none()
            && fs::read_dir(&dir).is_ok_and(|mut entries| entries.next().is_some())
        {
            "it has files that zan did not put there"
        } else {
            return Ok(());
        };
        Err(Diagnostic::new(
            Code::SettingInvalid,
            format!("zan cannot put the copies into `{}`: {why}", self.dir),
        )
        .hint("Give another directory: `zan vendor DIR`"))
    }

    /// Make the directory match the manifest.
    fn update(&self, cx: &Context, global: &GlobalArgs, out: &Output) -> Result<Done, Diagnostic> {
        let mut record = Vec::new();
        let mut new = Vec::new();
        let mut edited = Vec::new();
        for entry in self.wanted() {
            let name = name(entry);
            let old = self.recorded().iter().find(|c| c.entry.name == entry.name);
            let old = old.filter(|c| commit(&c.entry) == commit(entry));
            let dir = self.at(&name);
            match old.filter(|_| dir.is_dir()) {
                Some(old) => {
                    if Files::read(&dir)?.checksum != old.files {
                        edited.push(name);
                    }
                    record.push(Copied {
                        entry: entry.clone(),
                        files: old.files.clone(),
                    });
                }
                None => new.push(entry),
            }
        }
        if !edited.is_empty() {
            out.warn(&format!(
                "{} has changes in {}, and zan leaves them as they are",
                self.dir,
                and_list(&edited)
            ));
        }
        let staging = native(self.ws, STAGING);
        clear_staging(self.ws)?;
        let made = self.stage(&new, cx, global, out)?;
        let extra = self.extra();
        self.keeps_edits(&made, &extra)?;

        let removed = staging.join("old");
        fs::create_dir_all(&removed).map_err(io_error("create", &removed))?;
        let parent = native(self.ws, &self.dir);
        fs::create_dir_all(&parent).map_err(io_error("create", &parent))?;
        for copy in &made {
            let name = name(&copy.entry);
            swap(
                &staging.join("new").join(&name),
                &self.at(&name),
                &removed.join(&name),
            )?;
        }
        for name in &extra {
            let dir = self.at(name);
            if dir.is_dir() {
                zan_fs::rename(&dir, removed.join(name)).map_err(io_error("remove", &dir))?;
            }
        }
        let done = Done {
            copied: made.len(),
            removed: extra.len(),
        };
        record.extend(made);
        self.write_record(&record)?;
        clear_staging(self.ws)?;
        Ok(done)
    }

    /// Copy the commits of `new` into the staging directory.
    fn stage(
        &self,
        new: &[&PackageEntry],
        cx: &Context,
        global: &GlobalArgs,
        out: &Output,
    ) -> Result<Vec<Copied>, Diagnostic> {
        if new.is_empty() {
            return Ok(Vec::new());
        }
        let staging = format!("{STAGING}/new");
        let (pins, user_urls) = sync::pins(self.manifest)?;
        let names: BTreeSet<String> = new.iter().map(|e| name(e)).collect();
        let steps: Vec<Step> = pins
            .into_iter()
            .filter(|pin| names.contains(&pin.name))
            .map(|pin| Step::Checkout {
                dir: join(&staging, &pin.name),
                url: pin.url,
                commit: pin.rev,
            })
            .collect();
        let store = open_store(&cx.dirs)?;
        let git = LazyGit::for_command(&store, global)?;
        let known = BTreeMap::new();
        let mut runner = Runner::new(self.ws, &staging, &git, &user_urls, &known);
        let result = runner.run_all(&steps);
        for warning in &runner.warnings {
            out.warn_diagnostic(warning);
        }
        result?;
        let mut made = Vec::new();
        for entry in new {
            let name = name(entry);
            let dir = native(self.ws, &staging).join(&name);
            let git = dir.join(".git");
            zan_fs::remove_dir_all(&git).map_err(io_error("remove", &git))?;
            let files = Files::read(&dir)?;
            if let Some(file) = files.lfs {
                return Err(Diagnostic::new(
                    Code::SettingInvalid,
                    format!("{name} has files in Git LFS, and zan cannot copy them"),
                )
                .detail(format!("one of them is `{file}`")));
            }
            made.push(Copied {
                entry: (*entry).clone(),
                files: files.checksum,
            });
        }
        Ok(made)
    }

    /// The recorded copies that the manifest does not need.
    fn extra(&self) -> Vec<String> {
        let recorded = self.recorded().iter();
        recorded
            .filter(|c| !self.wanted().any(|e| e.name == c.entry.name))
            .map(|c| name(&c.entry))
            .collect()
    }

    /// zan replaces or removes only the copies that nobody edited.
    fn keeps_edits(&self, made: &[Copied], extra: &[String]) -> Result<(), Diagnostic> {
        let mut edited = Vec::new();
        for name in made
            .iter()
            .map(|c| name(&c.entry))
            .chain(extra.iter().cloned())
        {
            let dir = self.at(&name);
            if fs::symlink_metadata(&dir).is_err() {
                continue;
            }
            let now = Files::read(&dir)?.checksum;
            // `made` has the checksum of a copy that a stopped run put
            // into its place.
            let mut known = self.recorded().iter().chain(made);
            if !known.any(|c| self::name(&c.entry) == name && c.files == now) {
                edited.push(self.rel(&name));
            }
        }
        if edited.is_empty() {
            return Ok(());
        }
        Err(Diagnostic::new(
            Code::HashMismatch,
            format!(
                "{} {} files that are not in a commit of the package, and `zan vendor` would remove them",
                and_list(&edited),
                if edited.len() == 1 { "has" } else { "have" },
            ),
        )
        .hint("Save your changes in another place, remove the directory and run `zan vendor` again"))
    }

    fn write_record(&self, copies: &[Copied]) -> Result<(), Diagnostic> {
        let file = native(self.ws, &self.dir).join(RECORD);
        let text = record_text(copies);
        if fs::read_to_string(&file).is_ok_and(|old| old == text) {
            return Ok(());
        }
        write(&file, &text)
    }

    /// The entry of the overrides for the copy of `entry`.
    fn path_entry(&self, entry: &PackageEntry) -> PackageEntry {
        let dir = self.rel(&name(entry));
        let dir = match &entry.source {
            Source::Git {
                sub_dir: Some(sub), ..
            } => join(&dir, sub),
            _ => dir,
        };
        PackageEntry {
            source: Source::Path { dir, copy: false },
            ..entry.clone()
        }
    }

    /// `zan vendor --check`: compare the copies with the manifest and with
    /// their checksums. This changes nothing and uses no network.
    fn check(&self, out: &Output) -> Result<(), Diagnostic> {
        let mut wrong = Vec::new();
        let mut total = 0;
        for entry in self.wanted() {
            total += 1;
            let name = name(entry);
            let (rel, dir) = (self.rel(&name), self.at(&name));
            let copy = self.recorded().iter().find(|c| c.entry.name == entry.name);
            let copy = copy.filter(|_| dir.is_dir());
            wrong.push(match copy {
                None => format!("{rel} is missing"),
                Some(copy) if commit(&copy.entry) != commit(entry) => {
                    format!("{rel} is not at the commit of the manifest")
                }
                Some(copy) if Files::read(&dir)?.checksum != copy.files => {
                    format!("{rel} does not have the files of its commit")
                }
                Some(_) => continue,
            });
        }
        for name in self.extra() {
            wrong.push(format!("the project does not need {}", self.rel(&name)));
        }
        if wrong.is_empty() {
            out.done(&self.done_event(&Done::default(), out));
            out.summary(&format!(
                "{} in {} {} the manifest",
                format::count(total, "copy", "copies"),
                self.dir,
                if total == 1 { "matches" } else { "match" },
            ));
            return Ok(());
        }
        let error = Diagnostic::new(
            Code::ManifestOutOfDate,
            format!("the copies in {} do not match the manifest", self.dir),
        );
        Err(wrong
            .into_iter()
            .fold(error, Diagnostic::detail)
            .hint("Run `zan vendor` to update the copies"))
    }

    /// The event at the end of `zan vendor`.
    fn done_event(&self, done: &Done, out: &Output) -> Event {
        Event::new("vendor.done", out.elapsed_ms())
            .field("dir", self.dir.clone())
            .field("packages", self.wanted().count())
            .field("copied", done.copied)
            .field("removed", done.removed)
    }

    fn last_line(&self, done: &Done, first: bool, out: &Output) {
        let total = self.wanted().count();
        if out.mode() == Mode::Json {
            out.done(&self.done_event(done, out));
            return;
        }
        let packages = format::count(total as u64, "package", "packages");
        let mut parts = Vec::new();
        if done.copied > 0 {
            parts.push(format!("copied {}", done.copied));
        }
        if done.removed > 0 {
            parts.push(format!("removed {}", done.removed));
        }
        if parts.is_empty() {
            parts.push("nothing changed".to_owned());
        }
        out.summary(&format!(
            "The build uses {packages} in {}: {}",
            self.dir,
            parts.join(", ")
        ));
        if first {
            out.note(
                "Git ignores `.lake`, so run `zan vendor` once in each new clone of the project",
            );
        }
    }
}

/// Put the copy `new` in the place `dir`, and move the old one to `old`.
/// The build files of the old one stay: Lake builds again what changed.
fn swap(new: &Path, dir: &Path, old: &Path) -> Result<(), Diagnostic> {
    if fs::symlink_metadata(dir).is_ok() {
        let (build, from) = (new.join(".lake"), dir.join(".lake"));
        if from.is_dir() {
            // The checkout makes an empty `.lake`.
            let _ = fs::remove_dir(&build);
            zan_fs::rename(&from, &build).map_err(io_error("move", &from))?;
        }
        zan_fs::rename(dir, old).map_err(io_error("move", dir))?;
    }
    zan_fs::rename(new, dir).map_err(io_error("move", new))
}

/// Write the entries for the copies into [`OVERRIDES_FILE`]. The other
/// entries stay as they are: they are the user's.
fn write_overrides(place: &Place<'_>, out: &Output) -> Result<(), Diagnostic> {
    let file = native(place.ws, OVERRIDES_FILE);
    let mut kept = Vec::new();
    let mut packages = Vec::new();
    if let Some((bytes, manifest)) = read_manifest(place.ws, OVERRIDES_FILE)? {
        let value: Value = serde_json::from_slice(&bytes).unwrap_or_default();
        for (i, entry) in manifest.packages.iter().enumerate() {
            let ours = match &entry.source {
                Source::Path { dir, .. } => {
                    dir.starts_with(&format!("{}/", place.dir))
                        || record_dir(place.ws, dir).is_some()
                }
                Source::Git { .. } => false,
            } || crate::shared::mark(&value["packages"][i]).is_some();
            if !ours {
                kept.push(entry.name.clone());
                packages.push(value["packages"][i].clone());
            }
        }
    }
    let mut other = Vec::new();
    for entry in place.wanted() {
        if kept.contains(&entry.name) {
            other.push(name(entry));
        } else {
            packages.push(entry_json(&place.path_entry(entry)));
        }
    }
    if !other.is_empty() {
        out.warn(&format!(
            "{OVERRIDES_FILE} has another source for {}, and the build uses that one",
            and_list(&other)
        ));
    }
    if packages.is_empty() {
        zan_fs::clean_file(&file);
        return Ok(());
    }
    let text = packages_text("schemaVersion", &packages);
    if fs::read_to_string(&file).is_ok_and(|old| old == text) {
        return Ok(());
    }
    write(&file, &text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_directory_is_inside_the_project() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path();
        fs::create_dir_all(ws.join("sub")).unwrap();
        let of = |cwd: &Path, dir: &str| directory(ws, cwd, Path::new(dir)).ok();
        assert_eq!(of(ws, "vendor").as_deref(), Some("vendor"));
        assert_eq!(of(ws, "./a/b/").as_deref(), Some("a/b"));
        let sub = ws.join("sub");
        assert_eq!(of(&sub, "../vendor").as_deref(), Some("vendor"));
        assert_eq!(of(&sub, "v").as_deref(), Some("sub/v"));
        for bad in [".", "..", "../x", ".lake/vendor", ".git/x", "a/.."] {
            assert_eq!(of(ws, bad), None, "{bad}");
        }
    }

    #[test]
    fn the_checksum_is_of_the_paths_and_the_text() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = |name: &str, files: &[(&str, &str)]| {
            let root = tmp.path().join(name);
            for (file, text) in files {
                let file = root.join(file);
                fs::create_dir_all(file.parent().unwrap()).unwrap();
                fs::write(file, text).unwrap();
            }
            Files::read(&root).unwrap()
        };
        let one = dir("1", &[("a/b", "x\ny\n"), ("c", "z")]);
        let same = [
            ("c", "z"),
            ("c.hash", "1"),
            ("a/b", "x\r\ny\r\n"),
            (".lake/x", "1"),
        ];
        assert_eq!(dir("2", &same), one);
        assert_ne!(
            dir("7", &[("a/b", "x\ny\n"), ("c", "z"), ("d.hash", "1")]),
            one
        );
        assert_ne!(dir("3", &[("a/b", "x\ny\n"), ("d", "z")]), one);
        assert_ne!(dir("4", &[("a/b", "x\ny"), ("c", "z")]), one);
        assert_ne!(dir("5", &[("a/b", "x\ny\n")]), one);
        let pointer = "version https://git-lfs.github.com/spec/v1\noid sha256:0\n";
        assert_eq!(dir("6", &[("big", pointer)]).lfs.as_deref(), Some("big"));
    }

    #[test]
    fn the_nearest_record_above_a_package_counts() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path();
        fs::create_dir_all(ws.join("a/vendor/p/sub")).unwrap();
        fs::write(ws.join("a/vendor").join(RECORD), "{}").unwrap();
        let of = |dir: &str| record_dir(ws, dir);
        assert_eq!(of("a/vendor/p").as_deref(), Some("a/vendor"));
        assert_eq!(of("./a/vendor/p/sub").as_deref(), Some("a/vendor"));
        for other in ["a", "b/p", "../a/vendor/p", "/a/vendor/p", "a/vendor"] {
            assert_eq!(of(other), None, "{other}");
        }
    }
}
