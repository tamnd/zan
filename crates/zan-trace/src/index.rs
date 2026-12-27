//! The trace index: what the last run found for each module, with the
//! facts of the file system that the result depends on.
//!
//! A run that finds the same facts, the same settings and the same results
//! for the imports of a module takes the result of the module from the
//! index. It does not read the trace, the `.hash` files or the source. The
//! plan must be the same as without the index, byte for byte, so each
//! doubt computes the module again:
//!
//! - The key of the index is the format, the zan build, the settings of
//!   the workspace and the settings of the caller. Another key ignores the
//!   whole index.
//! - A fact that is too new is not kept: a change in the same tick of the
//!   clock can keep the fingerprint. "Too new" is a time after the start
//!   of the run minus [`SETTLE`].
//! - A fact on another device than the index is not kept, as the clocks
//!   of two file systems can differ.
//! - A module whose result Lake decides by the times of the files (no
//!   trace, a trace that Lake cannot read, or an old form of a trace) is
//!   not kept.
//! - A damaged file, a file of another format or a file from the future
//!   is ignored. A write that fails is silent: [`IndexStats::notes`] says
//!   why.
//! - An index on a network file system or in user space (FUSE) is not
//!   used: the time of a directory there can stay when an entry changes.
//!
//! A run in which each module came from the index or went to it also
//! keeps its answer: when no fact changed, the next run with the same
//! targets takes the reports as they are (see `answer`).
//!
//! # The file
//!
//! `ZANTIDX\0`, the format (`u32`), the key (32 bytes), the start of the
//! run (nanoseconds since 1970), the length of the body (`u64`), the body,
//! and a MurmurHash64A checksum of all bytes before it. The body has the
//! facts, the entries of the modules and the module lists of the globs.

use std::collections::HashMap;
use std::fmt::Debug;
use std::hash::BuildHasher as _;
use std::io::{Read as _, Write as _};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use hashbrown::HashTable;
use sha2::{Digest as _, Sha256};

use crate::ahead;
use crate::codec::{In, Out};
use crate::probe::{self, Fact, Fp, Seen};
use crate::workspace::{Executable, Library, Package, Workspace};

const MAGIC: [u8; 8] = *b"ZANTIDX\0";

/// The version of the format. A change of the bytes or of the meaning of
/// an entry must change it. Format 2 adds the tag 18 of
/// [`crate::Unknown::Hidden`], which format 1 does not have. Format 3 adds
/// [`crate::Report::shows_log`]. Format 4 adds
/// [`crate::Report::warnings`], and the warnings in the log of a trace.
const FORMAT: u32 = 4;

/// The largest index that zan reads.
const MAX_SIZE: u64 = 256 << 20;

/// How far the clock of the file system can be from the clock of zan.
const SKEW: Duration = Duration::from_secs(1);

/// How old a fact must be at the start of a run to be kept: three seconds
/// for a coarse clock of a file system, and [`SKEW`].
pub const SETTLE: Duration = Duration::from_secs(4);

const CHECKSUM_SEED: u64 = 0x7a61_6e5f_7472_6163;

/// How [`crate::trace_workspace_with`] uses the trace index.
#[derive(Debug, Clone)]
pub struct IndexConfig {
    /// The index file, such as `.lake/zan-trace-index` in the root
    /// package. Its directory must be there; zan does not make it.
    pub path: PathBuf,
    /// The settings of the caller that change the result, such as the
    /// environment of Lake. Another salt ignores the index.
    pub salt: String,
    /// How old a fact must be to be kept ([`SETTLE`]).
    pub settle: Duration,
    /// Whether zan may write the index. It is `false` for `--frozen`.
    pub write: bool,
}

impl IndexConfig {
    /// An index at `path` with the default settle time, that zan may
    /// write.
    pub fn new(path: PathBuf, salt: String) -> IndexConfig {
        IndexConfig {
            path,
            salt,
            settle: SETTLE,
            write: true,
        }
    }
}

/// What the trace index did in one run.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IndexStats {
    /// Whether zan read an index with the same key.
    pub loaded: bool,
    /// Whether the reports are the kept answer of the last run, because
    /// each fact that they depend on is the same.
    pub answered: bool,
    /// The modules whose result came from the index.
    pub reused: usize,
    /// The modules that zan computed.
    pub computed: usize,
    /// The computed modules that went to the new index.
    pub stored: usize,
    /// Whether zan wrote a new index.
    pub written: bool,
    /// Why the index was not read or not written, for `--verbose`.
    pub notes: Vec<String>,
}

/// The key of an index: all that changes the result of a module but the
/// facts of the files.
struct Key(Sha256);

impl Key {
    fn put(&mut self, what: &str, value: &dyn Debug) {
        self.0.update(what.as_bytes());
        self.0.update(b"=");
        self.0.update(format!("{value:?}").as_bytes());
        self.0.update(b"\n");
    }
}

/// The key of the index for a workspace. Each field of the workspace is
/// named, so that a new field does not compile until it is in the key.
pub(crate) fn key(ws: &Workspace, salt: &str) -> [u8; 32] {
    let mut k = Key(Sha256::new());
    k.put("format", &FORMAT);
    k.put("zan", &env!("CARGO_PKG_VERSION"));
    k.put("commit", &option_env!("ZAN_BUILD_COMMIT"));
    k.put("exe", &exe_identity());
    k.put("os", &(std::env::consts::OS, std::env::consts::ARCH));
    let Workspace {
        packages,
        tag,
        toolchain,
        platform_target,
        lake_cache,
        // It enters only the link of an executable.
        deployment_target: _,
        // The targets choose the modules, not their results.
        targets: _,
    } = ws;
    k.put("tag", tag);
    k.put("toolchain", toolchain);
    k.put("platform_target", platform_target);
    k.put("lake_cache", lake_cache);
    k.put("packages", &packages.len());
    for pkg in packages {
        package_key(&mut k, pkg);
    }
    k.put("salt", &salt);
    k.0.finalize().into()
}

/// The binary of zan as the key sees it: the device, the inode, the size
/// and the time of the last change of the bytes. Two builds of the same
/// version have other binaries, and a new build or an update writes a new
/// file. The time of the last change of the inode and the mode do not
/// enter: a hard link to the binary or a `chmod` changes them, but not the
/// bytes. `None` if zan cannot find or `stat` its binary.
fn exe_identity() -> Option<(u64, u64, u64, (i64, i64))> {
    let path = std::env::current_exe().ok()?;
    let Seen::Here(fp) = probe::stat(&path) else {
        return None;
    };
    Some((fp.dev, fp.ino, fp.size, fp.mtime))
}

/// `native_dir`, `bin_dir`, [`Library::native`] and [`Executable::link`]
/// do not enter: the index has only modules, and no object files, static
/// libraries or executables.
fn package_key(k: &mut Key, pkg: &Package) {
    let Package {
        name,
        id,
        dir,
        lib_dir,
        ir_dir,
        native_dir: _,
        bin_dir: _,
        cache_read,
        cache_write,
        copies,
        libs,
        exes,
        extern_libs,
    } = pkg;
    k.put("package", name);
    k.put("id", id);
    k.put("dir", dir);
    k.put("lib_dir", lib_dir);
    k.put("ir_dir", ir_dir);
    k.put("cache", &(cache_read, cache_write, copies));
    k.put("extern_libs", extern_libs);
    k.put("libs", &libs.len());
    for lib in libs {
        library_key(k, lib);
    }
    k.put("exes", &exes.len());
    for exe in exes {
        let Executable { root, lib, link: _ } = exe;
        k.put("root", root);
        library_key(k, lib);
    }
}

fn library_key(k: &mut Key, lib: &Library) {
    let Library {
        name,
        src_dir,
        roots,
        globs,
        options,
        lean_args,
        platform_independent,
        precompile_imports,
        should_precompile,
        native_libs,
        custom_deps,
        known_dep,
        needs,
        unknown,
        hidden,
        requires_module_system,
        allow_non_modules,
        checkout,
        native: _,
    } = lib;
    k.put("library", name);
    k.put("src_dir", src_dir);
    k.put("roots", roots);
    k.put("globs", globs);
    k.put("options", options);
    k.put("lean_args", lean_args);
    k.put("platform_independent", platform_independent);
    k.put("precompile", &(precompile_imports, should_precompile));
    k.put("native_libs", native_libs);
    k.put("custom_deps", custom_deps);
    k.put("known_dep", known_dep);
    k.put("needs", needs);
    k.put("unknown", unknown);
    k.put("hidden", hidden);
    k.put(
        "module_system",
        &(requires_module_system, allow_non_modules),
    );
    k.put("checkout", checkout);
}

/// Which facts a run may keep.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Racy {
    /// The newest time that a kept fact can have, in nanoseconds.
    limit: i128,
    /// The device of the index.
    dev: u64,
}

impl Racy {
    /// The rule for a run that started at `start`, with the index in
    /// `dir`. `None` if the directory is not there: zan then keeps
    /// nothing.
    pub(crate) fn new(start: SystemTime, settle: Duration, dir: &Path) -> Option<Racy> {
        let Seen::Here(fp) = probe::stat(dir) else {
            return None;
        };
        let start = nanos(start)?;
        let settle = i128::try_from(settle.as_nanos()).ok()?;
        Some(Racy {
            limit: start - settle,
            dev: fp.dev,
        })
    }

    /// Whether a fact may be kept. An error is not a fact: its cause can
    /// pass, and it can depend on the user.
    pub(crate) fn keeps(&self, seen: &Seen) -> bool {
        match seen {
            Seen::Here(fp) => fp.dev == self.dev && fp.newest_ns() < self.limit,
            Seen::Absent => true,
            Seen::Error(_) => false,
        }
    }
}

/// Nanoseconds since 1970, or `None` before 1970.
fn nanos(t: SystemTime) -> Option<i128> {
    let d = t.duration_since(UNIX_EPOCH).ok()?;
    i128::try_from(d.as_nanos()).ok()
}

/// The entry of one module in an index.
#[derive(Debug, Clone)]
pub(crate) struct Entry {
    /// The fact of the source file, if the module has one.
    pub(crate) source: Option<usize>,
    /// The bytes of the header of the source.
    pub(crate) header: Range<usize>,
    /// The bytes of what the module is: its library, its problem and the
    /// path of its source.
    pub(crate) ident: Range<usize>,
    /// The digest of the results of the imports.
    pub(crate) imports: u128,
    /// The digest of the result that the importers see.
    pub(crate) public: u128,
    /// The facts of the result.
    pub(crate) facts: Vec<usize>,
    /// The bytes of the result.
    pub(crate) done: Range<usize>,
    /// All bytes of the entry, for a copy as it is.
    pub(crate) raw: Range<usize>,
}

/// The module list of one glob, as (package, library, glob) indices.
#[derive(Debug, Clone)]
pub(crate) struct Listing {
    /// The bytes of the names.
    pub(crate) names: Range<usize>,
    /// The facts of the directories.
    pub(crate) facts: Vec<usize>,
    /// All bytes of the module list, for a copy as it is.
    pub(crate) raw: Range<usize>,
}

/// An index that zan read.
#[derive(Debug)]
pub(crate) struct Index {
    bytes: Vec<u8>,
    facts: Vec<Fact>,
    /// The bytes of the facts, after their number.
    fact_bytes: Range<usize>,
    /// The facts that no entry and no module list has.
    unused: usize,
    /// The entries, by the bytes of the module name.
    entries: HashMap<Vec<u8>, Entry>,
    listings: HashMap<(usize, usize, usize), Listing>,
    /// For each fact, whether it is the same now, once zan has looked.
    same: Vec<Option<bool>>,
}

impl Index {
    /// Read the index at `path` with this key. The error says why it is
    /// not used.
    pub(crate) fn load(path: &Path, key: &[u8; 32], now: SystemTime) -> Result<Index, String> {
        let bytes = read_file(path)?;
        let body = check(&bytes, MAGIC, key, now)?;
        parse(bytes, body).ok_or_else(|| "the index is damaged".to_owned())
    }

    /// The size of the index in bytes.
    pub(crate) fn size(&self) -> usize {
        self.bytes.len()
    }

    /// The bytes of a part of the index.
    pub(crate) fn at(&self, range: &Range<usize>) -> &[u8] {
        &self.bytes[range.clone()]
    }

    /// The entry of a module, by the bytes of its name.
    pub(crate) fn entry(&self, name: &[u8]) -> Option<&Entry> {
        self.entries.get(name)
    }

    /// The entries, by the bytes of the module names.
    pub(crate) fn entries(&self) -> impl Iterator<Item = (&[u8], &Entry)> {
        self.entries.iter().map(|(k, v)| (k.as_slice(), v))
    }

    pub(crate) fn listing(&self, id: (usize, usize, usize)) -> Option<&Listing> {
        self.listings.get(&id)
    }

    pub(crate) fn listings(&self) -> impl Iterator<Item = ((usize, usize, usize), &Listing)> {
        self.listings.iter().map(|(k, v)| (*k, v))
    }

    pub(crate) fn fact(&self, id: usize) -> &Fact {
        &self.facts[id]
    }

    /// Look at the facts `ids` that zan has not looked at, with many
    /// threads.
    pub(crate) fn verify(&mut self, ids: &[usize]) {
        let mut todo: Vec<usize> = ids
            .iter()
            .copied()
            .filter(|&i| self.same[i].is_none())
            .collect();
        todo.sort_unstable();
        todo.dedup();
        let paths: Vec<PathBuf> = todo.iter().map(|&i| self.facts[i].path.clone()).collect();
        for (i, seen) in todo.into_iter().zip(ahead::map(&paths, probe::stat)) {
            self.same[i] = Some(seen == self.facts[i].seen);
        }
    }

    /// Whether all facts `ids` are the same now. A fact that zan has not
    /// looked at is not.
    pub(crate) fn all_same(&self, ids: &[usize]) -> bool {
        ids.iter().all(|&i| self.same[i] == Some(true))
    }
}

/// Read a file of the index, at most [`MAX_SIZE`] bytes.
pub(crate) fn read_file(path: &Path) -> Result<Vec<u8>, String> {
    let mut file = std::fs::File::open(path).map_err(|e| format!("no file: {e}"))?;
    let size = file.metadata().map_err(|e| e.to_string())?.len();
    if size > MAX_SIZE {
        return Err(format!("the file has {size} bytes"));
    }
    let mut bytes = Vec::with_capacity(usize::try_from(size).unwrap_or(0));
    file.read_to_end(&mut bytes).map_err(|e| e.to_string())?;
    Ok(bytes)
}

/// Check the frame of a file that starts with `magic`, and give the range
/// of the body.
pub(crate) fn check(
    bytes: &[u8],
    magic: [u8; 8],
    key: &[u8; 32],
    now: SystemTime,
) -> Result<Range<usize>, String> {
    let head = magic.len() + 4 + 32 + 16 + 8;
    if bytes.len() < head + 8 || !bytes.starts_with(&magic) {
        return Err("not an index".to_owned());
    }
    let (data, sum) = bytes.split_at(bytes.len() - 8);
    let sum = u64::from_le_bytes(sum.try_into().map_err(|_| "short")?);
    if zan_hash::murmur64a(data, CHECKSUM_SEED) != sum {
        return Err("the checksum of the index differs".to_owned());
    }
    let mut r = In::new(&data[magic.len()..]);
    let format = r
        .take(4)
        .and_then(|b| b.try_into().ok())
        .map(u32::from_le_bytes);
    if format != Some(FORMAT) {
        return Err(format!("another format of the index: {format:?}"));
    }
    if r.take(32) != Some(key.as_slice()) {
        return Err("the settings or the zan build changed".to_owned());
    }
    let start = r.u128().map(u128::cast_signed);
    let late = nanos(now + SKEW);
    if start.is_none() || late.is_none() || start > late {
        return Err("the index is from the future: the clock changed".to_owned());
    }
    let len = r.u64().and_then(|n| usize::try_from(n).ok());
    let begin = magic.len() + r.at();
    match len {
        Some(n) if begin.checked_add(n) == Some(data.len()) => Ok(begin..data.len()),
        _ => Err("the index is damaged".to_owned()),
    }
}

/// Read the body of an index.
fn parse(bytes: Vec<u8>, body: Range<usize>) -> Option<Index> {
    let base = body.start;
    let mut r = In::new(&bytes[body]);
    let n = r.len()?;
    let mut facts = Vec::with_capacity(n);
    let facts_start = base + r.at();
    for _ in 0..n {
        let path = r.path()?;
        facts.push(Fact {
            path,
            seen: seen_of(&mut r)?,
        });
    }
    let fact_bytes = facts_start..base + r.at();
    let mut used = vec![false; n];
    // A number that is a place, not a count: `In::len` would hold it
    // to the bytes that are left.
    let place = |r: &mut In<'_>| r.num().and_then(|i| usize::try_from(i).ok());
    let fact = |r: &mut In<'_>| place(r).filter(|&i| i < n);
    let range = |r: &mut In<'_>| {
        let len = r.len()?;
        let start = base + r.at();
        r.take(len)?;
        Some(start..start + len)
    };
    let mut entries = HashMap::new();
    for _ in 0..r.len()? {
        let begin = base + r.at();
        let name = r.bytes()?.to_vec();
        let source = match r.num()? {
            0 => None,
            i => Some(usize::try_from(i - 1).ok().filter(|&i| i < n)?),
        };
        let header = range(&mut r)?;
        let ident = range(&mut r)?;
        let imports = r.u128()?;
        let public = r.u128()?;
        let ids: Vec<usize> = (0..r.len()?).map(|_| fact(&mut r)).collect::<Option<_>>()?;
        let done = range(&mut r)?;
        for &i in ids.iter().chain(&source) {
            used[i] = true;
        }
        let entry = Entry {
            source,
            header,
            ident,
            imports,
            public,
            facts: ids,
            done,
            raw: begin..base + r.at(),
        };
        entries.insert(name, entry);
    }
    let mut listings = HashMap::new();
    for _ in 0..r.len()? {
        let begin = base + r.at();
        let id = (place(&mut r)?, place(&mut r)?, place(&mut r)?);
        let names = range(&mut r)?;
        let ids: Vec<usize> = (0..r.len()?).map(|_| fact(&mut r)).collect::<Option<_>>()?;
        for &i in &ids {
            used[i] = true;
        }
        let listing = Listing {
            names,
            facts: ids,
            raw: begin..base + r.at(),
        };
        listings.insert(id, listing);
    }
    r.is_done().then(|| Index {
        bytes,
        same: vec![None; facts.len()],
        facts,
        fact_bytes,
        unused: used.iter().filter(|&&u| !u).count(),
        entries,
        listings,
    })
}

pub(crate) fn put_seen(out: &mut Out, seen: &Seen) {
    match seen {
        Seen::Absent => out.u8(0),
        Seen::Here(fp) => {
            out.u8(1);
            out.num(fp.dev);
            out.num(fp.ino);
            out.num(u64::from(fp.mode));
            out.num(fp.size);
            for (s, ns) in [fp.mtime, fp.ctime] {
                out.int(s);
                out.int(ns);
            }
        }
        Seen::Error(code) => {
            out.u8(2);
            out.int(i64::from(*code));
        }
    }
}

pub(crate) fn seen_of(r: &mut In<'_>) -> Option<Seen> {
    Some(match r.u8()? {
        0 => Seen::Absent,
        1 => Seen::Here(Fp {
            dev: r.num()?,
            ino: r.num()?,
            mode: u32::try_from(r.num()?).ok()?,
            size: r.num()?,
            mtime: (r.int()?, r.int()?),
            ctime: (r.int()?, r.int()?),
        }),
        2 => Seen::Error(i32::try_from(r.int()?).ok()?),
        _ => return None,
    })
}

/// A new index.
///
/// A builder on an old index starts with the facts of the old index as
/// they are, so that an old entry or module list goes to the new index
/// as its bytes: its fact numbers stay right. The facts that no entry has
/// any more stay too, until there are too many of them.
#[derive(Debug, Default)]
pub(crate) struct Builder {
    /// The number of the old facts that come first, and their bytes.
    base: usize,
    base_bytes: Vec<u8>,
    /// Whether the old entries go as their bytes.
    raw: bool,
    facts: Vec<Fact>,
    /// For each new fact, its place in `facts`, found by [`fact_hash`].
    ids: HashTable<usize>,
    entries: Out,
    n_entries: usize,
    listings: Out,
    n_listings: usize,
}

/// One new entry, with its facts as values.
#[derive(Debug)]
pub(crate) struct NewEntry<'a> {
    pub(crate) name: &'a [u8],
    pub(crate) source: Option<&'a Fact>,
    pub(crate) header: &'a [u8],
    pub(crate) ident: &'a [u8],
    pub(crate) imports: u128,
    pub(crate) public: u128,
    pub(crate) facts: &'a [Fact],
    pub(crate) done: &'a [u8],
}

impl Builder {
    /// A builder that keeps the facts of `old` first, if at most a
    /// quarter of them are not used. Else it starts empty, and the new
    /// index has only the facts that it uses.
    pub(crate) fn on(old: &Index) -> Builder {
        if old.unused * 4 > old.facts.len() {
            let mut b = Builder::default();
            b.reserve(old.facts.len() - old.unused);
            return b;
        }
        Builder {
            base: old.facts.len(),
            base_bytes: old.at(&old.fact_bytes).to_vec(),
            raw: true,
            ..Builder::default()
        }
    }

    /// Make room for `n` new facts.
    pub(crate) fn reserve(&mut self, n: usize) {
        self.facts.reserve(n);
        let facts = &self.facts;
        self.ids.reserve(n, |&i| fact_hash(&facts[i]));
    }

    /// The number of a fact: one hash, and one copy of a new fact.
    fn id(&mut self, fact: &Fact) -> usize {
        let hash = fact_hash(fact);
        let facts = &self.facts;
        if let Some(&i) = self.ids.find(hash, |&i| facts[i] == *fact) {
            return self.base + i;
        }
        let i = self.facts.len();
        self.facts.push(fact.clone());
        let facts = &self.facts;
        self.ids.insert_unique(hash, i, |&j| fact_hash(&facts[j]));
        self.base + i
    }

    /// Add an entry. `false` if a path cannot be written.
    pub(crate) fn entry(&mut self, e: &NewEntry<'_>) -> bool {
        if !e
            .facts
            .iter()
            .chain(e.source)
            .all(|f| codec_path_ok(&f.path))
        {
            return false;
        }
        let source = e.source.map_or(0, |f| self.id(f) + 1);
        let ids: Vec<usize> = e.facts.iter().map(|f| self.id(f)).collect();
        let out = &mut self.entries;
        out.bytes(e.name);
        out.len(source);
        out.bytes(e.header);
        out.bytes(e.ident);
        out.u128(e.imports);
        out.u128(e.public);
        out.len(ids.len());
        for id in ids {
            out.len(id);
        }
        out.bytes(e.done);
        self.n_entries += 1;
        true
    }

    /// Add an entry of an old index as it is. The builder must be on
    /// this index, or empty.
    pub(crate) fn copy(&mut self, old: &Index, name: &[u8], e: &Entry) -> bool {
        if self.raw {
            self.entries.0.extend_from_slice(old.at(&e.raw));
            self.n_entries += 1;
            return true;
        }
        let facts: Vec<Fact> = e.facts.iter().map(|&i| old.fact(i).clone()).collect();
        self.entry(&NewEntry {
            name,
            source: e.source.map(|i| old.fact(i)),
            header: old.at(&e.header),
            ident: old.at(&e.ident),
            imports: e.imports,
            public: e.public,
            facts: &facts,
            done: old.at(&e.done),
        })
    }

    /// Add a module list of an old index as it is. The builder must be on
    /// this index, or empty.
    pub(crate) fn copy_listing(&mut self, old: &Index, id: (usize, usize, usize), l: &Listing) {
        if self.raw {
            self.listings.0.extend_from_slice(old.at(&l.raw));
            self.n_listings += 1;
            return;
        }
        let facts: Vec<Fact> = l.facts.iter().map(|&i| old.fact(i).clone()).collect();
        self.listing(id, old.at(&l.names), &facts);
    }

    /// Add the module list of a glob, with the bytes of the names.
    pub(crate) fn listing(&mut self, id: (usize, usize, usize), names: &[u8], facts: &[Fact]) {
        if !facts.iter().all(|f| codec_path_ok(&f.path)) {
            return;
        }
        let ids: Vec<usize> = facts.iter().map(|f| self.id(f)).collect();
        let out = &mut self.listings;
        out.len(id.0);
        out.len(id.1);
        out.len(id.2);
        out.bytes(names);
        out.len(ids.len());
        for id in ids {
            out.len(id);
        }
        self.n_listings += 1;
    }

    /// Write the index to `path`, for a run that started at `start`, and
    /// give its size. The error says why it was not written.
    pub(crate) fn write(
        self,
        path: &Path,
        key: &[u8; 32],
        start: SystemTime,
    ) -> Result<usize, String> {
        let mut body = Out::default();
        body.len(self.base + self.facts.len());
        body.0.extend_from_slice(&self.base_bytes);
        for fact in &self.facts {
            body.path(&fact.path);
            put_seen(&mut body, &fact.seen);
        }
        body.len(self.n_entries);
        body.0.extend_from_slice(&self.entries.0);
        body.len(self.n_listings);
        body.0.extend_from_slice(&self.listings.0);
        write_file(path, MAGIC, key, start, &body.0)
    }
}

/// Write a file of the index: `magic`, the format, the key, the start of
/// the run, the body and the checksum. The value is its size; the error
/// says why it was not written.
pub(crate) fn write_file(
    path: &Path,
    magic: [u8; 8],
    key: &[u8; 32],
    start: SystemTime,
    body: &[u8],
) -> Result<usize, String> {
    let mut out = Out(magic.to_vec());
    out.0.extend_from_slice(&FORMAT.to_le_bytes());
    out.0.extend_from_slice(key);
    out.u128(
        nanos(start)
            .ok_or("the clock is before 1970")?
            .cast_unsigned(),
    );
    out.u64(body.len() as u64);
    out.0.extend_from_slice(body);
    let sum = zan_hash::murmur64a(&out.0, CHECKSUM_SEED);
    out.u64(sum);
    let mut file = zan_fs::AtomicOptions::new()
        .sync(false)
        .sync_dir(false)
        .create(path)
        .map_err(|e| e.to_string())?;
    // The clock of the file system must be the clock of zan, or the
    // rule of the settle time means nothing.
    let made = file
        .file()
        .metadata()
        .and_then(|m| m.modified())
        .map_err(|e| e.to_string())?;
    let now = SystemTime::now();
    let apart = made
        .duration_since(now)
        .or_else(|_| now.duration_since(made))
        .unwrap_or(Duration::MAX);
    if apart > SKEW {
        return Err(format!(
            "the clock of the file system is {apart:?} from the clock of zan"
        ));
    }
    file.write_all(&out.0).map_err(|e| e.to_string())?;
    file.commit().map_err(|e| e.to_string())?;
    Ok(out.0.len())
}

/// The hash of a fact in the table of a [`Builder`]. It is only in
/// memory: no file depends on it.
fn fact_hash(fact: &Fact) -> u64 {
    foldhash::fast::FixedState::default().hash_one(fact)
}

fn codec_path_ok(path: &Path) -> bool {
    crate::codec::path_bytes(path).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fact(path: &str, seen: Seen) -> Fact {
        Fact {
            path: PathBuf::from(path),
            seen,
        }
    }

    /// A `chmod` of the binary changes the time of its inode, as a hard
    /// link does. The full `stat` of the binary changes with it, so a key
    /// with that `stat` would change too. The identity in the key stays.
    #[cfg(unix)]
    #[test]
    fn a_chmod_of_the_binary_keeps_its_identity() {
        let exe = std::env::current_exe().unwrap_or_else(|e| panic!("{e}"));
        let identity = exe_identity();
        assert!(identity.is_some());
        let seen = probe::stat(&exe);
        std::thread::sleep(Duration::from_millis(50));
        let mode = std::fs::metadata(&exe)
            .unwrap_or_else(|e| panic!("{e}"))
            .permissions();
        std::fs::set_permissions(&exe, mode).unwrap_or_else(|e| panic!("{e}"));
        assert_ne!(probe::stat(&exe), seen);
        assert_eq!(exe_identity(), identity);
    }

    fn write_one(dir: &Path, key: &[u8; 32]) -> PathBuf {
        let path = dir.join("index");
        let mut b = Builder::default();
        // The source is a file of its own: the write changes the time of
        // the directory.
        let source = dir.join("source");
        std::fs::write(&source, b"x").unwrap_or_else(|e| panic!("{e}"));
        let here = probe::stat(&source);
        let facts = [fact("/a", Seen::Absent), fact("/b", Seen::Error(13))];
        assert!(b.entry(&NewEntry {
            name: b"A",
            source: Some(&Fact {
                path: source,
                seen: here,
            }),
            header: b"h",
            ident: b"i",
            imports: 1,
            public: 2,
            facts: &facts,
            done: b"d",
        }));
        b.listing((0, 1, 2), b"names", &facts[..1]);
        b.write(&path, key, SystemTime::now())
            .unwrap_or_else(|e| panic!("{e}"));
        path
    }

    /// A workspace with each field named, so that a new field of
    /// [`Workspace`], [`Package`] or [`Library`] does not compile here
    /// until the test changes it too.
    fn sample() -> Workspace {
        let lib = Library {
            name: zan_imports::Name::parse("L"),
            src_dir: PathBuf::from("/p"),
            roots: Vec::new(),
            globs: Vec::new(),
            options: crate::LeanOptions::new(),
            lean_args: Vec::new(),
            platform_independent: None,
            precompile_imports: false,
            should_precompile: false,
            native_libs: None,
            custom_deps: None,
            known_dep: None,
            needs: Vec::new(),
            unknown: None,
            checkout: None,
            hidden: None,
            requires_module_system: false,
            allow_non_modules: false,
            native: crate::Native::of_name("L"),
        };
        let pkg = Package {
            name: zan_imports::Name::parse("p"),
            id: None,
            dir: PathBuf::from("/p"),
            lib_dir: PathBuf::from("/p/lib"),
            ir_dir: PathBuf::from("/p/ir"),
            native_dir: PathBuf::from("/p/native"),
            bin_dir: PathBuf::from("/p/bin"),
            cache_read: false,
            cache_write: false,
            copies: crate::workspace::Copies::Needed,
            libs: vec![lib.clone()],
            exes: vec![Executable {
                root: zan_imports::Name::parse("Main"),
                lib,
                link: crate::ExeLink::of_file("L"),
            }],
            extern_libs: false,
        };
        Workspace {
            packages: vec![pkg],
            tag: "v4.36.0".to_owned(),
            toolchain: crate::Toolchain {
                version_core: "4.36.0".to_owned(),
                githash: "abc".to_owned(),
            },
            platform_target: None,
            deployment_target: None,
            lake_cache: PathBuf::from("/cache"),
            targets: None,
        }
    }

    type Change = fn(&mut Workspace);

    /// One change of each setting that a result depends on.
    fn changes() -> Vec<(&'static str, Change)> {
        use crate::workspace::{Glob, Target};
        vec![
            ("packages", |ws| ws.packages.push(ws.packages[0].clone())),
            ("tag", |ws| ws.tag = "v4.37.0".to_owned()),
            ("version_core", |ws| ws.toolchain.version_core.push('1')),
            ("githash", |ws| ws.toolchain.githash.push('1')),
            ("platform_target", |ws| {
                ws.platform_target = Some("x".to_owned());
            }),
            ("lake_cache", |ws| ws.lake_cache.push("x")),
            ("package name", |ws| {
                ws.packages[0].name = zan_imports::Name::parse("q");
            }),
            ("id", |ws| ws.packages[0].id = Some("p".to_owned())),
            ("dir", |ws| ws.packages[0].dir.push("x")),
            ("lib_dir", |ws| ws.packages[0].lib_dir.push("x")),
            ("ir_dir", |ws| ws.packages[0].ir_dir.push("x")),
            ("cache_read", |ws| ws.packages[0].cache_read = true),
            ("cache_write", |ws| ws.packages[0].cache_write = true),
            ("copies", |ws| {
                ws.packages[0].copies = crate::workspace::Copies::All;
            }),
            ("libs", |ws| ws.packages[0].libs.clear()),
            ("exes", |ws| ws.packages[0].exes.clear()),
            ("exe root", |ws| {
                ws.packages[0].exes[0].root = zan_imports::Name::parse("M");
            }),
            ("exe lib", |ws| {
                ws.packages[0].exes[0].lib.lean_args.push("-x".to_owned());
            }),
            ("extern_libs", |ws| ws.packages[0].extern_libs = true),
            ("library name", |ws| {
                ws.packages[0].libs[0].name = zan_imports::Name::parse("M");
            }),
            ("src_dir", |ws| ws.packages[0].libs[0].src_dir.push("x")),
            ("roots", |ws| {
                ws.packages[0].libs[0]
                    .roots
                    .push(zan_imports::Name::parse("L"));
            }),
            ("globs", |ws| {
                let g = Glob::Submodules(zan_imports::Name::parse("L"));
                ws.packages[0].libs[0].globs.push(g);
            }),
            ("options", |ws| {
                let v = crate::OptionValue::Bool(true);
                ws.packages[0].libs[0]
                    .options
                    .insert(zan_imports::Name::parse("o"), v);
            }),
            ("lean_args", |ws| {
                ws.packages[0].libs[0].lean_args.push("-x".to_owned());
            }),
            ("platform_independent", |ws| {
                ws.packages[0].libs[0].platform_independent = Some(true);
            }),
            ("precompile_imports", |ws| {
                ws.packages[0].libs[0].precompile_imports = true;
            }),
            ("should_precompile", |ws| {
                ws.packages[0].libs[0].should_precompile = true;
            }),
            ("native_libs", |ws| {
                ws.packages[0].libs[0].native_libs = Some("n".to_owned());
            }),
            ("custom_deps", |ws| {
                ws.packages[0].libs[0].custom_deps = Some("c".to_owned());
            }),
            ("known_dep", |ws| {
                let dep = crate::KnownDep::WidgetJsAll(PathBuf::from("/w"));
                ws.packages[0].libs[0].known_dep = Some(dep);
            }),
            ("needs", |ws| {
                ws.packages[0].libs[0].needs = vec![Target::Library(0, 0)];
            }),
            ("unknown", |ws| {
                ws.packages[0].libs[0].unknown = Some("u".to_owned());
            }),
            ("requires_module_system", |ws| {
                ws.packages[0].libs[0].requires_module_system = true;
            }),
            ("allow_non_modules", |ws| {
                ws.packages[0].libs[0].allow_non_modules = true;
            }),
            ("checkout", |ws| {
                ws.packages[0].libs[0].checkout = Some("c".to_owned());
            }),
        ]
    }

    #[test]
    fn each_setting_changes_the_key() {
        use crate::workspace::Target;
        let base = key(&sample(), "salt");
        assert_eq!(key(&sample(), "salt"), base);
        assert_ne!(key(&sample(), "other salt"), base);
        let mut ws = sample();
        ws.packages[0].libs[0].lean_args.push("-y".to_owned());
        assert_ne!(key(&ws, "salt"), base);
        // The settings of the object files do not enter a module.
        ws = sample();
        ws.packages[0].native_dir.push("x");
        ws.packages[0].libs[0].native.lib_name.push('x');
        assert_eq!(key(&ws, "salt"), base);
        // The targets choose the modules, not their results.
        ws = sample();
        ws.targets = Some(vec![Target::Library(0, 0)]);
        assert_eq!(key(&ws, "salt"), base);
        for (what, change) in changes() {
            let mut ws = sample();
            change(&mut ws);
            assert_ne!(key(&ws, "salt"), base, "{what}");
        }
    }

    #[test]
    fn an_index_comes_back_the_same() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let path = write_one(dir.path(), &[7; 32]);
        let mut index =
            Index::load(&path, &[7; 32], SystemTime::now()).unwrap_or_else(|e| panic!("{e}"));
        let e = index
            .entry(b"A")
            .cloned()
            .unwrap_or_else(|| panic!("no entry"));
        assert_eq!(index.at(&e.header), b"h");
        assert_eq!(index.at(&e.ident), b"i");
        assert_eq!(index.at(&e.done), b"d");
        assert_eq!((e.imports, e.public), (1, 2));
        assert_eq!(index.fact(e.facts[1]).seen, Seen::Error(13));
        let source = e.source.unwrap_or_else(|| panic!("no source"));
        index.verify(&[source]);
        assert!(index.all_same(&[source]));
        assert!(!index.all_same(&e.facts));
        let l = index
            .listing((0, 1, 2))
            .unwrap_or_else(|| panic!("no listing"));
        assert_eq!(index.at(&l.names), b"names");
    }

    /// The entries and module lists of an index, with their facts as
    /// values.
    fn values(index: &Index) -> Vec<String> {
        let facts =
            |ids: &[usize]| -> Vec<Fact> { ids.iter().map(|&i| index.fact(i).clone()).collect() };
        let mut all = Vec::new();
        for (name, e) in index.entries() {
            let source = e.source.map(|i| index.fact(i).clone());
            let parts = [&e.header, &e.ident, &e.done].map(|r| index.at(r));
            let digests = (e.imports, e.public);
            let ids = facts(&e.facts);
            all.push(format!("{name:?} {source:?} {parts:?} {digests:?} {ids:?}"));
        }
        for (id, l) in index.listings() {
            let ids = facts(&l.facts);
            all.push(format!("{id:?} {:?} {ids:?}", index.at(&l.names)));
        }
        all.sort();
        all
    }

    #[test]
    fn an_old_entry_goes_to_the_new_index_as_its_bytes() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let path = write_one(dir.path(), &[7; 32]);
        let old = Index::load(&path, &[7; 32], SystemTime::now()).unwrap_or_else(|e| panic!("{e}"));
        let new = [fact("/b", Seen::Error(13)), fact("/c", Seen::Absent)];
        let e = NewEntry {
            name: b"B",
            source: None,
            header: b"h2",
            ident: b"i2",
            imports: 3,
            public: 4,
            facts: &new,
            done: b"d2",
        };
        let mut both = Vec::new();
        for mut b in [Builder::on(&old), Builder::default()] {
            assert!(b.entry(&e));
            let a = old.entry(b"A").unwrap_or_else(|| panic!("no entry"));
            assert!(b.copy(&old, b"A", a));
            let l = old
                .listing((0, 1, 2))
                .unwrap_or_else(|| panic!("no listing"));
            b.copy_listing(&old, (0, 1, 2), l);
            b.write(&path, &[7; 32], SystemTime::now())
                .unwrap_or_else(|e| panic!("{e}"));
            let index =
                Index::load(&path, &[7; 32], SystemTime::now()).unwrap_or_else(|e| panic!("{e}"));
            both.push((values(&index), index.facts.len(), index.unused));
        }
        assert_eq!(both[0].0, both[1].0);
        assert_eq!(both[0].0.len(), 3);
        // The old facts stay first; `/b` is there two times on the old
        // index.
        assert_eq!((both[0].1, both[0].2), (old.facts.len() + 2, 0));
        assert_eq!((both[1].1, both[1].2), (4, 0));
    }

    #[test]
    fn an_index_with_many_unused_facts_is_written_again() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let path = write_one(dir.path(), &[7; 32]);
        let old = Index::load(&path, &[7; 32], SystemTime::now()).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(old.unused, 0);
        // Only the listing stays: the source and `/b` are not used.
        let mut b = Builder::on(&old);
        let l = old
            .listing((0, 1, 2))
            .unwrap_or_else(|| panic!("no listing"));
        b.copy_listing(&old, (0, 1, 2), l);
        b.write(&path, &[7; 32], SystemTime::now())
            .unwrap_or_else(|e| panic!("{e}"));
        let index =
            Index::load(&path, &[7; 32], SystemTime::now()).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!((index.facts.len(), index.unused), (3, 2));
        assert!(!Builder::on(&index).raw);
    }

    #[test]
    fn a_damaged_or_foreign_index_is_ignored() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let path = write_one(dir.path(), &[7; 32]);
        let now = SystemTime::now();
        assert!(Index::load(&path, &[8; 32], now).is_err());
        let past = now - Duration::from_secs(60);
        assert!(Index::load(&path, &[7; 32], past).is_err());
        let good = std::fs::read(&path).unwrap_or_else(|e| panic!("{e}"));
        for i in [0, 9, 50, good.len() / 2, good.len() - 1] {
            let mut bad = good.clone();
            bad[i] ^= 1;
            std::fs::write(&path, &bad).unwrap_or_else(|e| panic!("{e}"));
            assert!(Index::load(&path, &[7; 32], now).is_err(), "byte {i}");
        }
        std::fs::write(&path, &good[..good.len() - 3]).unwrap_or_else(|e| panic!("{e}"));
        assert!(Index::load(&path, &[7; 32], now).is_err());
    }

    #[test]
    fn an_index_of_another_format_is_not_read() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let path = write_one(dir.path(), &[7; 32]);
        let mut bytes = std::fs::read(&path).unwrap_or_else(|e| panic!("{e}"));
        // Format 1, as zan 0.0.11 writes it, with a good checksum.
        assert_ne!(FORMAT, 1);
        bytes[MAGIC.len()..MAGIC.len() + 4].copy_from_slice(&1_u32.to_le_bytes());
        let end = bytes.len() - 8;
        let sum = zan_hash::murmur64a(&bytes[..end], CHECKSUM_SEED);
        bytes[end..].copy_from_slice(&sum.to_le_bytes());
        std::fs::write(&path, &bytes).unwrap_or_else(|e| panic!("{e}"));
        let error = Index::load(&path, &[7; 32], SystemTime::now()).err();
        assert_eq!(
            error.as_deref(),
            Some("another format of the index: Some(1)")
        );
    }

    #[test]
    fn new_facts_and_other_devices_are_not_kept() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let file = dir.path().join("f");
        std::fs::write(&file, b"x").unwrap_or_else(|e| panic!("{e}"));
        let now = SystemTime::now();
        let racy = Racy::new(now, SETTLE, dir.path()).unwrap_or_else(|| panic!("no dir"));
        let seen = probe::stat(&file);
        assert!(!racy.keeps(&seen));
        let later = Racy::new(now + Duration::from_secs(10), SETTLE, dir.path())
            .unwrap_or_else(|| panic!("no dir"));
        assert!(later.keeps(&seen));
        let Seen::Here(mut fp) = seen else {
            panic!("no file");
        };
        fp.dev = fp.dev.wrapping_add(1);
        assert!(!later.keeps(&Seen::Here(fp)));
        assert!(later.keeps(&Seen::Absent));
        assert!(!later.keeps(&Seen::Error(13)));
        assert!(Racy::new(now, SETTLE, &dir.path().join("none")).is_none());
    }

    /// The numbers of the facts, and so the bytes of the file, do not
    /// depend on how the builder finds them: the same entries give the
    /// same file as with the `HashMap` of the builder before.
    #[test]
    fn the_same_entries_give_the_same_bytes() {
        use std::fmt::Write as _;
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let fp = |ino| Fp {
            dev: 1,
            ino,
            mode: 0o100_644,
            size: 3,
            mtime: (1_700_000_000, 5),
            ctime: (1_700_000_000, 7),
        };
        // The same fact many times, and the same path with another
        // fingerprint.
        let facts: Vec<Fact> = (0..40_u64)
            .map(|i| {
                let k = i % 11;
                let seen = match k % 3 {
                    0 => Seen::Absent,
                    1 => Seen::Here(fp(k)),
                    _ => Seen::Error(2),
                };
                fact(&format!("/p/{}", k % 4), seen)
            })
            .collect();
        let mut b = Builder::default();
        for (n, chunk) in facts.chunks(6).enumerate() {
            let name = format!("M{n}");
            assert!(b.entry(&NewEntry {
                name: name.as_bytes(),
                source: chunk.last(),
                header: b"h",
                ident: b"i",
                imports: n as u128,
                public: 7,
                facts: chunk,
                done: b"d",
            }));
        }
        b.listing((0, 1, 2), b"names", &facts[3..9]);
        let path = dir.path().join("index");
        let start = UNIX_EPOCH + Duration::from_hours(500_000);
        b.write(&path, &[9; 32], start)
            .unwrap_or_else(|e| panic!("{e}"));
        let bytes = std::fs::read(&path).unwrap_or_else(|e| panic!("{e}"));
        let mut sum = String::new();
        for byte in Sha256::digest(&bytes) {
            write!(sum, "{byte:02x}").unwrap_or_else(|e| panic!("{e}"));
        }
        // The SHA-256 of the file in format 4. The builder with no hash
        // table wrote the same bytes, but for the number of the format.
        let want = "8649c27cf1e0e9ef5007e583f68364fe052bb311da79712a3608ffd2f100f3b6";
        assert_eq!(sum, want, "{} bytes", bytes.len());
    }
}
