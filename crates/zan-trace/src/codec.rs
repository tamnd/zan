//! The bytes of the values in the trace index.
//!
//! Numbers are LEB128 varints, a text is its length and its UTF-8 bytes,
//! and an enum is a tag byte and its fields. A reader gives `None` for
//! bytes that it cannot read; the index is then not used.

use std::path::{Path, PathBuf};

use zan_hash::Hash;
use zan_imports::{Header, Import, Name, Part};

use crate::fetch::{Action, Restore, Shown};
use crate::module::Unknown;
use crate::workspace::{Class, Difference};

/// Bytes to write.
#[derive(Debug, Default)]
pub(crate) struct Out(pub(crate) Vec<u8>);

impl Out {
    pub(crate) fn u8(&mut self, v: u8) {
        self.0.push(v);
    }

    pub(crate) fn bool(&mut self, v: bool) {
        self.u8(u8::from(v));
    }

    pub(crate) fn num(&mut self, mut v: u64) {
        loop {
            let low = v.to_le_bytes()[0] & 0x7f;
            v >>= 7;
            if v == 0 {
                self.0.push(low);
                return;
            }
            self.0.push(low | 0x80);
        }
    }

    pub(crate) fn len(&mut self, v: usize) {
        self.num(v as u64);
    }

    pub(crate) fn int(&mut self, v: i64) {
        // Zigzag, so that small negative numbers stay short.
        self.num(((v << 1) ^ (v >> 63)).cast_unsigned());
    }

    pub(crate) fn u64(&mut self, v: u64) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }

    pub(crate) fn u128(&mut self, v: u128) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }

    pub(crate) fn bytes(&mut self, v: &[u8]) {
        self.len(v.len());
        self.0.extend_from_slice(v);
    }

    pub(crate) fn str(&mut self, v: &str) {
        self.bytes(v.as_bytes());
    }

    /// A path. `false` if the path cannot be written on this system.
    pub(crate) fn path(&mut self, v: &Path) -> bool {
        match path_bytes(v) {
            Some(b) => {
                self.bytes(b);
                true
            }
            None => false,
        }
    }

    pub(crate) fn name(&mut self, v: &Name) {
        self.len(v.parts().len());
        for part in v.parts() {
            match part {
                Part::Str(s) => {
                    self.u8(0);
                    self.str(s);
                }
                Part::Num(s) => {
                    self.u8(1);
                    self.str(s);
                }
            }
        }
    }

    pub(crate) fn header(&mut self, v: &Result<Header, Unknown>) {
        match v {
            Ok(h) => {
                self.u8(0);
                self.bool(h.is_module);
                self.len(h.imports.len());
                for i in &h.imports {
                    self.name(&i.module);
                    self.u8(u8::from(i.import_all)
                        | (u8::from(i.is_exported) << 1)
                        | (u8::from(i.is_meta) << 2));
                }
            }
            Err(why) => {
                self.u8(1);
                self.unknown(why);
            }
        }
    }

    pub(crate) fn unknown(&mut self, v: &Unknown) {
        let (tag, text): (u8, &str) = match v {
            Unknown::UntestedLake(s) => (0, s),
            Unknown::CustomTarget(s) => (1, s),
            Unknown::NativeLibs(s) => (2, s),
            Unknown::PostponeCompile(s) => (3, s),
            Unknown::PlatformTarget => (4, ""),
            Unknown::NotUtf8(s) => (5, s),
            Unknown::ImportsItself(s) => (6, s),
            Unknown::MissingArtifact(s) => (7, s),
            Unknown::Import(s) => (8, s),
            Unknown::Ambiguous(s) => (9, s),
            Unknown::MissingSource(s) => (10, s),
            Unknown::Header(s) => (11, s),
            Unknown::Cycle(s) => (12, s),
            Unknown::Trace(s) => (13, s),
            Unknown::Config(s) => (14, s),
            Unknown::Artifact(s) => (15, s),
            Unknown::CacheService(s) => (16, s),
            Unknown::Checkout(s) => (17, s),
            Unknown::Hidden(s) => (18, s),
        };
        self.u8(tag);
        self.str(text);
    }

    fn difference(&mut self, v: &Difference) {
        self.len(v.path.len());
        for p in &v.path {
            self.str(p);
        }
        self.str(&v.ours);
        self.str(&v.disk);
    }

    pub(crate) fn class(&mut self, v: &Class) {
        match v {
            Class::SameTree => self.u8(0),
            Class::SameDepHash => self.u8(1),
            Class::Differs(d) => {
                self.u8(2);
                self.difference(d);
            }
            Class::Unknown(why) => {
                self.u8(3);
                self.unknown(why);
            }
            Class::Recorded(None) => self.u8(4),
            Class::Recorded(Some(d)) => {
                self.u8(5);
                self.difference(d);
            }
            Class::NoTrace => self.u8(6),
        }
    }

    /// An action. `false` if a path cannot be written on this system.
    pub(crate) fn action(&mut self, v: &Action) -> bool {
        match v {
            Action::UpToDate => self.u8(0),
            Action::Restores(r) => {
                let (tag, path, shown) = match r {
                    Restore::Archive(p, s) => (1, p, s),
                    Restore::Cache(p, s) => (2, p, s),
                };
                self.u8(tag);
                self.u8(match shown {
                    Shown::Replayed => 0,
                    Shown::Reused => 1,
                    Shown::Unpacked => 2,
                });
                return self.path(path);
            }
            Action::Builds(s) => {
                self.u8(3);
                self.str(s);
            }
            Action::MayBuild(names) => {
                self.u8(4);
                self.len(names.len());
                for n in names {
                    self.name(n);
                }
            }
            Action::Mismatch(s) => {
                self.u8(5);
                self.str(s);
            }
            Action::Unknown(why) => {
                self.u8(6);
                self.unknown(why);
            }
        }
        true
    }
}

/// Bytes to read.
#[derive(Debug, Clone)]
pub(crate) struct In<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl<'a> In<'a> {
    pub(crate) fn new(bytes: &'a [u8]) -> In<'a> {
        In { bytes, at: 0 }
    }

    /// Where the reader is.
    pub(crate) fn at(&self) -> usize {
        self.at
    }

    /// Whether all bytes are read.
    pub(crate) fn is_done(&self) -> bool {
        self.at == self.bytes.len()
    }

    pub(crate) fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let end = self.at.checked_add(n)?;
        let out = self.bytes.get(self.at..end)?;
        self.at = end;
        Some(out)
    }

    pub(crate) fn u8(&mut self) -> Option<u8> {
        Some(self.take(1)?[0])
    }

    pub(crate) fn bool(&mut self) -> Option<bool> {
        match self.u8()? {
            0 => Some(false),
            1 => Some(true),
            _ => None,
        }
    }

    pub(crate) fn num(&mut self) -> Option<u64> {
        let mut v = 0_u64;
        for shift in (0..64).step_by(7) {
            let b = self.u8()?;
            v |= u64::from(b & 0x7f).checked_shl(shift)?;
            if b & 0x80 == 0 {
                return Some(v);
            }
        }
        None
    }

    pub(crate) fn len(&mut self) -> Option<usize> {
        let n = usize::try_from(self.num()?).ok()?;
        // A count can never be more than the bytes that are left.
        (n <= self.bytes.len() - self.at).then_some(n)
    }

    pub(crate) fn int(&mut self) -> Option<i64> {
        let v = self.num()?;
        Some((v >> 1).cast_signed() ^ -((v & 1).cast_signed()))
    }

    pub(crate) fn u64(&mut self) -> Option<u64> {
        Some(u64::from_le_bytes(self.take(8)?.try_into().ok()?))
    }

    pub(crate) fn u128(&mut self) -> Option<u128> {
        Some(u128::from_le_bytes(self.take(16)?.try_into().ok()?))
    }

    pub(crate) fn bytes(&mut self) -> Option<&'a [u8]> {
        let n = self.len()?;
        self.take(n)
    }

    pub(crate) fn str(&mut self) -> Option<&'a str> {
        std::str::from_utf8(self.bytes()?).ok()
    }

    pub(crate) fn string(&mut self) -> Option<String> {
        self.str().map(str::to_owned)
    }

    pub(crate) fn path(&mut self) -> Option<PathBuf> {
        path_of(self.bytes()?)
    }

    pub(crate) fn name(&mut self) -> Option<Name> {
        let n = self.len()?;
        let mut parts = Vec::with_capacity(n);
        for _ in 0..n {
            let part = match self.u8()? {
                0 => Part::Str(self.string()?),
                1 => Part::Num(self.string()?),
                _ => return None,
            };
            parts.push(part);
        }
        Some(Name::from_parts(parts))
    }

    pub(crate) fn header(&mut self) -> Option<Result<Header, Unknown>> {
        match self.u8()? {
            0 => {}
            1 => return Some(Err(self.unknown()?)),
            _ => return None,
        }
        let is_module = self.bool()?;
        let n = self.len()?;
        let mut imports = Vec::with_capacity(n);
        for _ in 0..n {
            let module = self.name()?;
            let flags = self.u8()?;
            if flags > 7 {
                return None;
            }
            imports.push(Import {
                module,
                import_all: flags & 1 != 0,
                is_exported: flags & 2 != 0,
                is_meta: flags & 4 != 0,
            });
        }
        Some(Ok(Header { imports, is_module }))
    }

    pub(crate) fn unknown(&mut self) -> Option<Unknown> {
        let tag = self.u8()?;
        let s = self.string()?;
        Some(match tag {
            0 => Unknown::UntestedLake(s),
            1 => Unknown::CustomTarget(s),
            2 => Unknown::NativeLibs(s),
            3 => Unknown::PostponeCompile(s),
            4 if s.is_empty() => Unknown::PlatformTarget,
            5 => Unknown::NotUtf8(s),
            6 => Unknown::ImportsItself(s),
            7 => Unknown::MissingArtifact(s),
            8 => Unknown::Import(s),
            9 => Unknown::Ambiguous(s),
            10 => Unknown::MissingSource(s),
            11 => Unknown::Header(s),
            12 => Unknown::Cycle(s),
            13 => Unknown::Trace(s),
            14 => Unknown::Config(s),
            15 => Unknown::Artifact(s),
            16 => Unknown::CacheService(s),
            17 => Unknown::Checkout(s),
            18 => Unknown::Hidden(s),
            _ => return None,
        })
    }

    fn difference(&mut self) -> Option<Difference> {
        let n = self.len()?;
        let mut path = Vec::with_capacity(n);
        for _ in 0..n {
            path.push(self.string()?);
        }
        Some(Difference {
            path,
            ours: self.string()?,
            disk: self.string()?,
        })
    }

    pub(crate) fn class(&mut self) -> Option<Class> {
        Some(match self.u8()? {
            0 => Class::SameTree,
            1 => Class::SameDepHash,
            2 => Class::Differs(self.difference()?),
            3 => Class::Unknown(self.unknown()?),
            4 => Class::Recorded(None),
            5 => Class::Recorded(Some(self.difference()?)),
            6 => Class::NoTrace,
            _ => return None,
        })
    }

    pub(crate) fn action(&mut self) -> Option<Action> {
        Some(match self.u8()? {
            0 => Action::UpToDate,
            tag @ (1 | 2) => {
                let shown = match self.u8()? {
                    0 => Shown::Replayed,
                    1 => Shown::Reused,
                    2 => Shown::Unpacked,
                    _ => return None,
                };
                let path = self.path()?;
                Action::Restores(if tag == 1 {
                    Restore::Archive(path, shown)
                } else {
                    Restore::Cache(path, shown)
                })
            }
            3 => Action::Builds(self.string()?),
            4 => {
                let n = self.len()?;
                let mut names = Vec::with_capacity(n);
                for _ in 0..n {
                    names.push(self.name()?);
                }
                Action::MayBuild(names)
            }
            5 => Action::Mismatch(self.string()?),
            6 => Action::Unknown(self.unknown()?),
            _ => return None,
        })
    }

    /// Nine hashes.
    pub(crate) fn hashes(&mut self) -> Option<[Hash; 9]> {
        let mut out = [Hash(0); 9];
        for h in &mut out {
            *h = Hash(self.u64()?);
        }
        Some(out)
    }
}

/// The bytes of a path, or `None` if the system cannot give them.
#[cfg(unix)]
#[allow(clippy::unnecessary_wraps, reason = "other systems give None")]
pub(crate) fn path_bytes(path: &Path) -> Option<&[u8]> {
    use std::os::unix::ffi::OsStrExt;
    Some(path.as_os_str().as_bytes())
}

/// The bytes of a path, or `None` if the system cannot give them.
#[cfg(not(unix))]
pub(crate) fn path_bytes(path: &Path) -> Option<&[u8]> {
    path.to_str().map(str::as_bytes)
}

/// A path from its bytes.
#[cfg(unix)]
#[allow(clippy::unnecessary_wraps, reason = "other systems give None")]
pub(crate) fn path_of(bytes: &[u8]) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    Some(PathBuf::from(std::ffi::OsStr::from_bytes(bytes)))
}

/// A path from its bytes.
#[cfg(not(unix))]
pub(crate) fn path_of(bytes: &[u8]) -> Option<PathBuf> {
    std::str::from_utf8(bytes).ok().map(PathBuf::from)
}

/// A 128-bit digest of bytes: two MurmurHash64A runs with other seeds.
/// The index uses it to see if a value changed, not against an attacker.
pub(crate) fn digest(bytes: &[u8]) -> u128 {
    let a = zan_hash::murmur64a(bytes, 0x7a61_6e5f_6964_7831);
    let b = zan_hash::murmur64a(bytes, 0x9e37_79b9_7f4a_7c15);
    (u128::from(a) << 64) | u128::from(b)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_come_back_the_same() {
        let mut out = Out::default();
        out.num(0);
        out.num(300);
        out.num(u64::MAX);
        out.int(-5);
        out.int(i64::MIN);
        out.str("Mathlib");
        let name = Name::parse("A.«b.c».1");
        out.name(&name);
        let header = zan_imports::parse("module\npublic import A.B\nmeta import C\n")
            .unwrap_or_else(|e| panic!("{e}"));
        out.header(&Ok(header.clone()));
        out.header(&Err(Unknown::PlatformTarget));
        let class = Class::Recorded(Some(Difference {
            path: vec!["deps".to_owned()],
            ours: "1".to_owned(),
            disk: "2".to_owned(),
        }));
        out.class(&class);
        let action = Action::Restores(Restore::Cache(PathBuf::from("/c/x.json"), Shown::Reused));
        assert!(out.action(&action));
        out.action(&Action::MayBuild(vec![name.clone()]));
        let mut r = In::new(&out.0);
        assert_eq!(r.num(), Some(0));
        assert_eq!(r.num(), Some(300));
        assert_eq!(r.num(), Some(u64::MAX));
        assert_eq!(r.int(), Some(-5));
        assert_eq!(r.int(), Some(i64::MIN));
        assert_eq!(r.str(), Some("Mathlib"));
        assert_eq!(r.name(), Some(name.clone()));
        assert_eq!(r.header(), Some(Ok(header)));
        assert_eq!(r.header(), Some(Err(Unknown::PlatformTarget)));
        assert_eq!(r.class(), Some(class));
        assert_eq!(r.action(), Some(action));
        assert_eq!(r.action(), Some(Action::MayBuild(vec![name])));
        assert!(r.is_done());
        assert_eq!(r.u8(), None);
    }

    #[test]
    fn short_or_wrong_bytes_give_none() {
        assert_eq!(In::new(&[0x80]).num(), None);
        assert_eq!(In::new(&[0xff; 11]).num(), None);
        assert_eq!(In::new(&[5, b'a']).str(), None);
        assert_eq!(In::new(&[2]).bool(), None);
        assert_eq!(In::new(&[99, 0]).unknown(), None);
        assert_ne!(digest(b"a"), digest(b"b"));
    }
}
