//! `bundle.json`, the list of all that is in a bundle.
//!
//! The text has one form only: zan writes it with [`Index::encode`], and
//! [`Index::parse`] accepts only the bytes that `encode` gives. So two
//! readers cannot see two different things in one index, for example with a
//! key that is there twice. It is still JSON, for other programs.

use std::fmt::{self, Write as _};

use zan_catalogue::Platform;
use zan_fetch::Sha256;
use zan_git::{Origin, RemoteUrl, RepoId, Rev, Scheme};

use crate::error::Error;
use crate::platform::{parse_platform, platform_name};
use crate::tar::{MAX_PATH, MAX_SIZE, packed_size};

/// The format that this zan writes and reads.
pub const FORMAT: u64 = 1;

/// The largest `bundle.json` in bytes. The one of a Mathlib project has
/// about 1.3 MB.
pub const MAX_INDEX: usize = 16 << 20;

/// The largest number of parts. A Mathlib project has about 9200.
pub const MAX_PARTS: usize = 100_000;

/// The largest zan binary in bytes.
pub const MAX_ZAN: u64 = 256 << 20;

/// The largest Git pack or toolchain archive in bytes. The tar header has
/// no room for a larger size.
pub const MAX_PART: u64 = MAX_SIZE;

/// The longest text in the index in bytes, for example a URL.
const MAX_TEXT: usize = 2048;

/// The start of the bytes that the bundle id hashes.
const ID_DOMAIN: &[u8] = b"zan-bundle-v1\n";

/// The toolchain archive for one platform.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Archive {
    /// The platform.
    pub platform: Platform,
    /// The file name of the archive, for example
    /// `lean-4.37.1-linux.tar.zst`.
    pub asset: String,
    /// The SHA-256 of the archive. The reader of a bundle has to compare it
    /// with the catalogue.
    pub sha256: Sha256,
}

/// A pinned commit of a Git package.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Commit {
    /// The URL as [`RemoteUrl::normalized`] gives it, so it has no user
    /// name and no password.
    pub url: String,
    /// The commit: 40 or 64 lowercase hex digits.
    pub rev: String,
}

/// One entry of the tar file after the index.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Part {
    /// The path in the tar file.
    pub path: String,
    /// The size in bytes.
    pub size: u64,
    /// The BLAKE3 of the bytes.
    pub blake3: blake3::Hash,
}

/// What a part is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// The zan binary for a platform.
    Zan(Platform),
    /// The pack of the commit with this position in [`Index::commits`].
    Git(usize),
    /// The archive with this position in [`Index::archives`].
    Toolchain(usize),
    /// The build files of the Mathlib module with this hash.
    Mathlib(u64),
}

impl Kind {
    /// The mode of the entry in the tar file.
    pub(crate) const fn mode(self) -> u32 {
        match self {
            Kind::Zan(_) => 0o755,
            _ => 0o644,
        }
    }

    /// The largest size of a part of this kind.
    const fn limit(self) -> u64 {
        match self {
            Kind::Zan(_) => MAX_ZAN,
            Kind::Git(_) | Kind::Toolchain(_) => MAX_PART,
            Kind::Mathlib(_) => zan_cache_mathlib::MAX_FILE_SIZE,
        }
    }
}

/// The bundle id. It names all that is in a bundle: each hash of the
/// index, and for a Git pack its commit.
///
/// git can write the same commit as different bytes, so the id leaves out
/// the size and the hash of a pack. The check of a pack against its commit
/// covers what the id leaves out.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct Id(blake3::Hash);

impl fmt::Display for Id {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0.to_hex())
    }
}

impl fmt::Debug for Id {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Id({self})")
    }
}

/// The path of the zan binary for `platform`.
pub fn zan_path(platform: Platform) -> String {
    let exe = if platform == Platform::Windows {
        ".exe"
    } else {
        ""
    };
    format!("zan/{}/zan{exe}", platform_name(platform))
}

/// The path of the pack of `commit`.
pub fn git_path(commit: &Commit) -> String {
    format!("git/{}/{}.pack", RepoId::of(&commit.url), commit.rev)
}

/// The path of the toolchain archive with the file name `asset`.
pub fn toolchain_path(asset: &str) -> String {
    format!("toolchains/{asset}")
}

/// The path of the build files of the Mathlib module with this hash.
pub fn ltar_path(hash: u64) -> String {
    format!("mathlib/{hash:016x}.ltar")
}

/// The list of all that is in a bundle. A value of this type keeps all
/// rules of the format.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Index {
    zan: String,
    toolchain: String,
    archives: Vec<Archive>,
    commits: Vec<Commit>,
    parts: Vec<Part>,
    /// The kinds of the parts, in their order.
    kinds: Vec<Kind>,
}

impl Index {
    /// The index for a new bundle. `sizes` has the path and the size of
    /// each part, in any order. The hashes are zero, and
    /// [`Writer`](crate::Writer) sets them.
    pub fn plan(
        zan: String,
        toolchain: String,
        mut archives: Vec<Archive>,
        mut commits: Vec<Commit>,
        sizes: Vec<(String, u64)>,
    ) -> Result<Self, Error> {
        archives.sort_by_key(|a| platform_name(a.platform));
        commits.sort();
        commits.dedup();
        let mut parts: Vec<Part> = sizes
            .into_iter()
            .map(|(path, size)| Part {
                path,
                size,
                blake3: blake3::Hash::from_bytes([0; 32]),
            })
            .collect();
        parts.sort_by(|a, b| order(&a.path).cmp(&order(&b.path)));
        Self::check(zan, toolchain, archives, commits, parts)
    }

    /// The version of the zan that made the bundle. The binaries in the
    /// bundle have the same version.
    pub fn zan(&self) -> &str {
        &self.zan
    }

    /// The full name of the toolchain, for example
    /// `leanprover/lean4:v4.37.1`.
    pub fn toolchain(&self) -> &str {
        &self.toolchain
    }

    /// The platforms of the bundle with their toolchain archives, sorted by
    /// the name of the platform.
    pub fn archives(&self) -> &[Archive] {
        &self.archives
    }

    /// The commits, sorted by URL.
    pub fn commits(&self) -> &[Commit] {
        &self.commits
    }

    /// The parts in the order of the tar file.
    pub fn parts(&self) -> &[Part] {
        &self.parts
    }

    /// What the part with the position `i` is.
    pub fn kind(&self, i: usize) -> Kind {
        self.kinds[i]
    }

    /// The size of the tar file in bytes.
    pub fn file_size(&self) -> u64 {
        // `MAX_PARTS` parts with `MAX_PART` bytes have less than 2^50 bytes.
        self.parts.iter().map(|p| packed_size(p.size)).sum::<u64>()
            + packed_size(self.encode().len() as u64)
            + crate::tar::END as u64
    }

    /// The bundle id.
    pub fn id(&self) -> Id {
        let mut hasher = blake3::Hasher::new();
        hasher.update(ID_DOMAIN);
        hasher.update(self.write(true).as_bytes());
        Id(hasher.finalize())
    }

    /// The bytes of `bundle.json`. Their number does not depend on the
    /// hashes of the parts.
    pub fn encode(&self) -> String {
        self.write(false)
    }

    pub(crate) fn set_hash(&mut self, i: usize, hash: blake3::Hash) {
        self.parts[i].blake3 = hash;
    }

    /// The text of the index. For the id, the parts of Git have only their
    /// path.
    fn write(&self, for_id: bool) -> String {
        let mut text = format!(
            "{{\n  \"format\": {FORMAT},\n  \"zan\": \"{}\",\n  \"toolchain\": \"{}\",\n",
            self.zan, self.toolchain
        );
        list(&mut text, "platforms", &self.archives, |text, a| {
            let _ = write!(
                text,
                r#"{{"platform": "{}", "asset": "{}", "sha256": "{}"}}"#,
                platform_name(a.platform),
                a.asset,
                a.sha256
            );
        });
        text.push_str(",\n");
        list(&mut text, "git", &self.commits, |text, c| {
            let _ = write!(text, r#"{{"url": "{}", "rev": "{}"}}"#, c.url, c.rev);
        });
        text.push_str(",\n");
        let parts: Vec<_> = self.parts.iter().zip(&self.kinds).collect();
        list(&mut text, "parts", &parts, |text, (p, kind)| {
            let _ = write!(text, r#"{{"path": "{}""#, p.path);
            if !(for_id && matches!(kind, Kind::Git(_))) {
                let _ = write!(
                    text,
                    r#", "size": {}, "blake3": "{}""#,
                    p.size,
                    p.blake3.to_hex()
                );
            }
            text.push('}');
        });
        text.push_str("\n}\n");
        text
    }

    /// Reads the bytes of `bundle.json` and checks all rules of the format.
    pub fn parse(bytes: &[u8]) -> Result<Self, Error> {
        if bytes.len() > MAX_INDEX {
            return Err(bad(format!("it has more than {MAX_INDEX} bytes")));
        }
        let text = std::str::from_utf8(bytes).map_err(|_| bad("it is not UTF-8"))?;
        let mut c = Cursor { text, at: 0 };
        c.literal("{\n  \"format\": ")
            .map_err(|_| Error::NotABundle)?;
        let format = c.number()?;
        if format != FORMAT {
            return Err(Error::NewerFormat { found: format });
        }
        c.literal(",\n  \"zan\": ")?;
        let zan = c.string()?;
        c.literal(",\n  \"toolchain\": ")?;
        let toolchain = c.string()?;
        c.literal(",\n  ")?;
        let archives = c.list("platforms", Platform::ALL.len(), |c| {
            c.literal("{\"platform\": ")?;
            let name = c.string()?;
            let platform = parse_platform(&name)
                .ok_or_else(|| bad(format!("zan does not know the platform `{name}`")))?;
            c.literal(", \"asset\": ")?;
            let asset = c.string()?;
            c.literal(", \"sha256\": ")?;
            let sha256 = c
                .string()?
                .parse()
                .map_err(|_| bad("a SHA-256 has not 64 hex digits"))?;
            c.literal("}")?;
            Ok(Archive {
                platform,
                asset,
                sha256,
            })
        })?;
        c.literal(",\n  ")?;
        let commits = c.list("git", MAX_PARTS, |c| {
            c.literal("{\"url\": ")?;
            let url = c.string()?;
            c.literal(", \"rev\": ")?;
            let rev = c.string()?;
            c.literal("}")?;
            Ok(Commit { url, rev })
        })?;
        c.literal(",\n  ")?;
        let parts = c.list("parts", MAX_PARTS, |c| {
            c.literal("{\"path\": ")?;
            let path = c.string()?;
            c.literal(", \"size\": ")?;
            let size = c.number()?;
            c.literal(", \"blake3\": ")?;
            let blake3 = blake3::Hash::from_hex(c.string()?)
                .map_err(|_| bad("a BLAKE3 has not 64 hex digits"))?;
            c.literal("}")?;
            Ok(Part { path, size, blake3 })
        })?;
        c.literal("\n}\n")?;
        if c.at != text.len() {
            return Err(bad("it has data after its end"));
        }
        let index = Self::check(zan, toolchain, archives, commits, parts)?;
        // The hex digits can still be in upper case.
        if index.encode().as_bytes() != bytes {
            return Err(bad("it is not written as zan writes it"));
        }
        Ok(index)
    }

    /// Checks all rules but the form of the text.
    fn check(
        zan: String,
        toolchain: String,
        archives: Vec<Archive>,
        commits: Vec<Commit>,
        parts: Vec<Part>,
    ) -> Result<Self, Error> {
        check_text("the zan version", &zan)?;
        check_text("the toolchain", &toolchain)?;
        if archives.is_empty() {
            return Err(bad("it has no platform"));
        }
        if !ascending(&archives, |a| platform_name(a.platform)) {
            return Err(bad("the platforms are not in order, or one is there twice"));
        }
        for archive in &archives {
            if !is_file_name(&archive.asset) {
                return Err(bad(format!(
                    "`{}` is not a file name for a toolchain archive",
                    archive.asset.escape_default()
                )));
            }
        }
        if !ascending(&commits, |c| (&c.url, &c.rev)) {
            return Err(bad("the commits are not in order, or one is there twice"));
        }
        for commit in &commits {
            check_commit(commit)?;
        }
        let mut fixed = fixed_parts(&archives, &commits);
        fixed.sort_by(|a, b| order(&a.0).cmp(&order(&b.0)));
        if parts.len() > MAX_PARTS {
            return Err(bad(format!("it has more than {MAX_PARTS} parts")));
        }
        if !ascending(&parts, |p| order(&p.path)) {
            return Err(bad("the parts are not in order, or one is there twice"));
        }
        let mut kinds = Vec::with_capacity(parts.len());
        for (i, part) in parts.iter().enumerate() {
            let kind = match fixed.get(i) {
                Some((path, kind)) if *path == part.path => *kind,
                Some((path, _)) => {
                    return Err(bad(format!("it has no part `{path}`")));
                }
                None => Kind::Mathlib(ltar_hash(&part.path).ok_or_else(|| {
                    bad(format!(
                        "the part `{}` has no use",
                        part.path.escape_default()
                    ))
                })?),
            };
            if part.path.len() > MAX_PATH {
                return Err(bad(format!("the path `{}` is too long", part.path)));
            }
            if part.size > kind.limit() {
                return Err(bad(format!(
                    "`{}` has {} bytes, and the limit is {}",
                    part.path,
                    part.size,
                    kind.limit()
                )));
            }
            kinds.push(kind);
        }
        if let Some((path, _)) = fixed.get(parts.len()) {
            return Err(bad(format!("it has no part `{path}`")));
        }
        Ok(Self {
            zan,
            toolchain,
            archives,
            commits,
            parts,
            kinds,
        })
    }
}

fn bad(why: impl Into<String>) -> Error {
    Error::BadIndex(why.into())
}

/// The parts that a bundle with these platforms and commits has.
fn fixed_parts(archives: &[Archive], commits: &[Commit]) -> Vec<(String, Kind)> {
    let mut parts = Vec::new();
    for (i, archive) in archives.iter().enumerate() {
        parts.push((zan_path(archive.platform), Kind::Zan(archive.platform)));
        parts.push((toolchain_path(&archive.asset), Kind::Toolchain(i)));
    }
    for (i, commit) in commits.iter().enumerate() {
        parts.push((git_path(commit), Kind::Git(i)));
    }
    parts
}

/// The key for the order of the parts: zan first, so that `tar` finds it
/// at once, then Git, the toolchains and Mathlib, then the path.
fn order(path: &str) -> (usize, &str) {
    let top = path.split('/').next().unwrap_or_default();
    let rank = ["zan", "git", "toolchains", "mathlib"]
        .iter()
        .position(|&t| t == top);
    (rank.unwrap_or(usize::MAX), path)
}

/// Whether each key is larger than the one before.
fn ascending<'a, T, K: Ord>(items: &'a [T], key: impl Fn(&'a T) -> K) -> bool {
    items.windows(2).all(|w| key(&w[0]) < key(&w[1]))
}

/// The text in the index has only ASCII that JSON writes as it is.
fn check_text(what: &str, text: &str) -> Result<(), Error> {
    if text.is_empty() || text.len() > MAX_TEXT || !text.bytes().all(is_plain) {
        return Err(bad(format!(
            "`{}` is not valid for {what}",
            text.escape_default()
        )));
    }
    Ok(())
}

fn is_plain(byte: u8) -> bool {
    matches!(byte, b' '..=b'~') && !matches!(byte, b'"' | b'\\')
}

/// A name with letters, digits and `.`, `_`, `-`, `+` that starts with a
/// letter or a digit, so it is a file name on each system.
fn is_file_name(name: &str) -> bool {
    name.starts_with(|c: char| c.is_ascii_alphanumeric())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'+'))
}

fn check_commit(commit: &Commit) -> Result<(), Error> {
    check_text("a Git URL", &commit.url)?;
    let url = RemoteUrl::parse(&commit.url, Origin::User)
        .ok()
        .filter(|url| url.scheme() != Scheme::File && url.normalized() == commit.url);
    if url.is_none() {
        return Err(bad(format!(
            "`{}` is not valid for a Git URL",
            zan_git::redact(&commit.url)
        )));
    }
    let rev = Rev::parse(&commit.rev).ok();
    if rev.is_none_or(|rev| rev.as_str() != commit.rev) {
        return Err(bad(format!(
            "`{}` is not a commit",
            commit.rev.escape_default()
        )));
    }
    Ok(())
}

/// The hash in the path of [`ltar_path`].
fn ltar_hash(path: &str) -> Option<u64> {
    let hex = path.strip_prefix("mathlib/")?.strip_suffix(".ltar")?;
    let hash = u64::from_str_radix(hex, 16).ok()?;
    (ltar_path(hash) == path).then_some(hash)
}

/// Writes `"<name>": [...]` with one item on each line.
fn list<T>(text: &mut String, name: &str, items: &[T], mut item: impl FnMut(&mut String, &T)) {
    let _ = write!(text, "  \"{name}\": [");
    for (i, one) in items.iter().enumerate() {
        text.push_str(if i == 0 { "\n    " } else { ",\n    " });
        item(text, one);
    }
    text.push_str(if items.is_empty() { "]" } else { "\n  ]" });
}

/// Reads the text of the index. It reads only the form that
/// [`Index::encode`] writes, and it makes no value before it saw the text
/// for it.
struct Cursor<'a> {
    text: &'a str,
    at: usize,
}

impl<'a> Cursor<'a> {
    fn rest(&self) -> &'a str {
        &self.text[self.at..]
    }

    fn unexpected(&self) -> Error {
        bad(format!("zan does not expect the text at byte {}", self.at))
    }

    fn take(&mut self, literal: &str) -> bool {
        let found = self.rest().starts_with(literal);
        if found {
            self.at += literal.len();
        }
        found
    }

    fn literal(&mut self, literal: &str) -> Result<(), Error> {
        if self.take(literal) {
            Ok(())
        } else {
            Err(self.unexpected())
        }
    }

    /// A string in quotes, with no escape.
    fn string(&mut self) -> Result<String, Error> {
        self.literal("\"")?;
        let rest = self.rest();
        let end = rest
            .bytes()
            .position(|b| !is_plain(b))
            .ok_or_else(|| self.unexpected())?;
        self.at += end;
        self.literal("\"")?;
        Ok(rest[..end].to_owned())
    }

    fn number(&mut self) -> Result<u64, Error> {
        let rest = self.rest();
        let end = rest
            .bytes()
            .position(|b| !b.is_ascii_digit())
            .unwrap_or(rest.len());
        let number = rest[..end].parse().map_err(|_| self.unexpected())?;
        self.at += end;
        Ok(number)
    }

    fn list<T>(
        &mut self,
        name: &str,
        max: usize,
        mut item: impl FnMut(&mut Self) -> Result<T, Error>,
    ) -> Result<Vec<T>, Error> {
        self.literal(&format!("\"{name}\": ["))?;
        let mut items = Vec::new();
        if self.take("]") {
            return Ok(items);
        }
        self.literal("\n    ")?;
        loop {
            if items.len() == max {
                return Err(bad(format!("`{name}` has more than {max} entries")));
            }
            items.push(item(self)?);
            if self.take("\n  ]") {
                return Ok(items);
            }
            self.literal(",\n    ")?;
        }
    }
}
