//! The binary form of the catalogue and its text dump.
//!
//! The binary form is small and fast to read. All numbers are unsigned
//! LEB128 varints, and signed numbers are zigzag-encoded first. A string is
//! its length and its UTF-8 bytes.
//!
//! ```text
//! catalogue = "ZCAT" schema:u32le generated_at:zigzag etag:opt-string
//!             count origin*
//! origin    = name:string url_template:string count release*
//! release   = tag:string version:string channel:u8 created_at:zigzag
//!             count asset*
//! asset     = flags:u8 size:varint [sha256:32] [unpacked]
//! unpacked  = size:varint entries:varint tree:32
//! ```
//!
//! In `flags`, the low 4 bits are the platform. Bit 4 tells if `sha256`
//! follows, bit 5 tells that the generator computed it, and bit 7 tells if
//! `unpacked` follows.

use std::fmt::{self, Write as _};

use zan_version::Channel;

use crate::{Asset, Catalogue, Origin, Platform, Release, Unpacked};

/// The first 4 bytes of the binary form.
pub const MAGIC: &[u8; 4] = b"ZCAT";

/// The schema version of the binary form that this crate reads and writes.
pub const SCHEMA: u32 = 1;

const PLATFORM_MASK: u8 = 0x0f;
const HAS_SHA256: u8 = 0x10;
const COMPUTED: u8 = 0x20;
const HAS_UNPACKED: u8 = 0x80;

/// The binary form cannot be read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodeError {
    /// The byte offset of the problem.
    pub offset: usize,
    /// What is wrong.
    pub reason: DecodeReason,
}

/// What is wrong with the binary form.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum DecodeReason {
    /// The data does not start with [`MAGIC`].
    Magic,
    /// The schema version is not [`SCHEMA`].
    Schema(u32),
    /// The data ends too early.
    Truncated,
    /// A varint is too long.
    Varint,
    /// A string is not UTF-8.
    Utf8,
    /// A platform or channel code is not known.
    Code(u8),
    /// Bytes follow the end of the catalogue.
    Trailing,
    /// The data breaks a rule of the format.
    Invalid(crate::Invalid),
}

impl fmt::Display for DecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let at = self.offset;
        match &self.reason {
            DecodeReason::Magic => write!(f, "the data is not a zan catalogue"),
            DecodeReason::Schema(found) => write!(
                f,
                "the catalogue has schema {found}, and this zan reads only schema {SCHEMA}"
            ),
            DecodeReason::Truncated => write!(f, "the catalogue ends at byte {at}"),
            DecodeReason::Varint => write!(f, "the catalogue has a bad number at byte {at}"),
            DecodeReason::Utf8 => write!(f, "the catalogue has a bad string at byte {at}"),
            DecodeReason::Code(code) => {
                write!(f, "the catalogue has an unknown code {code} at byte {at}")
            }
            DecodeReason::Trailing => write!(f, "the catalogue has extra data at byte {at}"),
            DecodeReason::Invalid(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for DecodeError {}

/// Write the binary form of a catalogue.
pub fn encode(catalogue: &Catalogue) -> Vec<u8> {
    let mut out = Vec::with_capacity(64 + catalogue.asset_count() * 40);
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&SCHEMA.to_le_bytes());
    put_signed(&mut out, catalogue.generated_at);
    match &catalogue.index_etag {
        None => out.push(0),
        Some(etag) => {
            out.push(1);
            put_str(&mut out, etag);
        }
    }
    put_len(&mut out, catalogue.origins.len());
    for origin in &catalogue.origins {
        put_str(&mut out, &origin.name);
        put_str(&mut out, &origin.url_template);
        put_len(&mut out, origin.releases.len());
        for release in &origin.releases {
            put_str(&mut out, &release.tag);
            put_str(&mut out, &release.version);
            out.push(channel_code(release.channel));
            put_signed(&mut out, release.created_at);
            put_len(&mut out, release.assets.len());
            for asset in &release.assets {
                let mut flags = asset.platform.code();
                if asset.sha256.is_some() {
                    flags |= HAS_SHA256;
                }
                if asset.computed {
                    flags |= COMPUTED;
                }
                if asset.unpacked.is_some() {
                    flags |= HAS_UNPACKED;
                }
                out.push(flags);
                put_varint(&mut out, asset.size);
                if let Some(sha256) = &asset.sha256 {
                    out.extend_from_slice(sha256);
                }
                if let Some(u) = &asset.unpacked {
                    put_varint(&mut out, u.size);
                    put_varint(&mut out, u64::from(u.entries));
                    out.extend_from_slice(&u.tree);
                }
            }
        }
    }
    out
}

/// Read the binary form of a catalogue and check its rules.
pub fn decode(bytes: &[u8]) -> Result<Catalogue, DecodeError> {
    let mut r = Reader { bytes, pos: 0 };
    if r.take(4)? != MAGIC {
        return Err(r.error_at(0, DecodeReason::Magic));
    }
    let schema = u32::from_le_bytes(r.array()?);
    if schema != SCHEMA {
        return Err(r.error_at(4, DecodeReason::Schema(schema)));
    }
    let generated_at = r.signed()?;
    let index_etag = match r.byte()? {
        0 => None,
        1 => Some(r.string()?),
        code => return Err(r.error(DecodeReason::Code(code))),
    };
    let mut origins = Vec::new();
    for _ in 0..r.len()? {
        let name = r.string()?;
        let url_template = r.string()?;
        let mut releases = Vec::new();
        for _ in 0..r.len()? {
            let tag = r.string()?;
            let version = r.string()?;
            let code = r.byte()?;
            let channel = channel_from_code(code).ok_or(r.error(DecodeReason::Code(code)))?;
            let created_at = r.signed()?;
            let mut assets = Vec::new();
            for _ in 0..r.len()? {
                let flags = r.byte()?;
                let known = PLATFORM_MASK | HAS_SHA256 | COMPUTED | HAS_UNPACKED;
                let platform = Platform::from_code(flags & PLATFORM_MASK)
                    .filter(|_| flags & !known == 0)
                    .ok_or(r.error(DecodeReason::Code(flags)))?;
                let size = r.varint()?;
                let sha256 = if flags & HAS_SHA256 == 0 {
                    None
                } else {
                    Some(r.array()?)
                };
                let unpacked = if flags & HAS_UNPACKED == 0 {
                    None
                } else {
                    let size = r.varint()?;
                    let entries =
                        u32::try_from(r.varint()?).map_err(|_| r.error(DecodeReason::Varint))?;
                    Some(Unpacked {
                        size,
                        entries,
                        tree: r.array()?,
                    })
                };
                assets.push(Asset {
                    platform,
                    size,
                    sha256,
                    computed: flags & COMPUTED != 0,
                    unpacked,
                });
            }
            releases.push(Release {
                tag,
                version,
                channel,
                created_at,
                assets,
            });
        }
        origins.push(Origin {
            name,
            url_template,
            releases,
        });
    }
    if r.pos != bytes.len() {
        return Err(r.error(DecodeReason::Trailing));
    }
    let catalogue = Catalogue {
        generated_at,
        index_etag,
        origins,
    };
    catalogue
        .validate()
        .map_err(|e| r.error_at(0, DecodeReason::Invalid(e)))?;
    Ok(catalogue)
}

/// Write the text dump of a catalogue.
///
/// The dump has one line for each origin, release and asset. It is next to
/// the binary form in the repository, so that a reviewer can read the
/// changes of a new catalogue.
pub fn to_text(catalogue: &Catalogue) -> String {
    let mut out = String::new();
    // Writes to a String do not fail.
    let _ = writeln!(out, "zan-catalogue schema {SCHEMA}");
    let _ = writeln!(out, "generated-at {}", catalogue.generated_at);
    if let Some(etag) = &catalogue.index_etag {
        let _ = writeln!(out, "index-etag {etag}");
    }
    for origin in &catalogue.origins {
        let _ = writeln!(out, "origin {} {}", origin.name, origin.url_template);
        for r in &origin.releases {
            let _ = writeln!(
                out,
                "  release {} {} {} {}",
                r.tag, r.version, r.channel, r.created_at
            );
            for a in &r.assets {
                let sha256 = a.sha256.as_ref().map_or_else(|| "-".to_owned(), |h| hex(h));
                let _ = write!(out, "    {} {} {sha256}", a.platform, a.size);
                if a.computed {
                    out.push_str(" computed");
                }
                if let Some(u) = &a.unpacked {
                    let _ = write!(out, " unpacked {} {} {}", u.size, u.entries, hex(&u.tree));
                }
                out.push('\n');
            }
        }
    }
    out
}

/// Lowercase hex of bytes.
pub fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push(char::from(DIGITS[usize::from(b >> 4)]));
        s.push(char::from(DIGITS[usize::from(b & 0xf)]));
    }
    s
}

fn channel_code(channel: Channel) -> u8 {
    match channel {
        Channel::Stable => 0,
        Channel::Beta => 1,
        Channel::Nightly => 2,
        Channel::LeanToolchain => 3,
    }
}

fn channel_from_code(code: u8) -> Option<Channel> {
    match code {
        0 => Some(Channel::Stable),
        1 => Some(Channel::Beta),
        2 => Some(Channel::Nightly),
        _ => None,
    }
}

fn put_varint(out: &mut Vec<u8>, mut n: u64) {
    while n >= 0x80 {
        // The mask keeps 7 bits, so the cast does not truncate.
        #[allow(clippy::cast_possible_truncation)]
        out.push((n as u8 & 0x7f) | 0x80);
        n >>= 7;
    }
    #[allow(clippy::cast_possible_truncation)]
    out.push(n as u8);
}

fn put_signed(out: &mut Vec<u8>, n: i64) {
    #[allow(clippy::cast_sign_loss)]
    put_varint(out, ((n << 1) ^ (n >> 63)) as u64);
}

fn put_len(out: &mut Vec<u8>, n: usize) {
    put_varint(out, n as u64);
}

fn put_str(out: &mut Vec<u8>, s: &str) {
    put_len(out, s.len());
    out.extend_from_slice(s.as_bytes());
}

struct Reader<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn error(&self, reason: DecodeReason) -> DecodeError {
        self.error_at(self.pos, reason)
    }

    #[allow(clippy::unused_self)]
    fn error_at(&self, offset: usize, reason: DecodeReason) -> DecodeError {
        DecodeError { offset, reason }
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8], DecodeError> {
        let end = self
            .pos
            .checked_add(n)
            .filter(|&end| end <= self.bytes.len())
            .ok_or(self.error(DecodeReason::Truncated))?;
        let slice = &self.bytes[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N], DecodeError> {
        let mut a = [0; N];
        a.copy_from_slice(self.take(N)?);
        Ok(a)
    }

    fn byte(&mut self) -> Result<u8, DecodeError> {
        Ok(self.take(1)?[0])
    }

    fn varint(&mut self) -> Result<u64, DecodeError> {
        let start = self.pos;
        let mut n = 0u64;
        for shift in (0..64).step_by(7) {
            let b = self.byte()?;
            let bits = u64::from(b & 0x7f);
            if shift == 63 && bits > 1 {
                return Err(self.error_at(start, DecodeReason::Varint));
            }
            n |= bits << shift;
            if b & 0x80 == 0 {
                return Ok(n);
            }
        }
        Err(self.error_at(start, DecodeReason::Varint))
    }

    fn signed(&mut self) -> Result<i64, DecodeError> {
        let n = self.varint()?;
        #[allow(clippy::cast_possible_wrap)]
        Ok((n >> 1) as i64 ^ -((n & 1) as i64))
    }

    fn len(&mut self) -> Result<usize, DecodeError> {
        let start = self.pos;
        let n = self.varint()?;
        // A count can never be larger than the rest of the data, because
        // each item takes at least one byte. This stops a huge allocation.
        usize::try_from(n)
            .ok()
            .filter(|&n| n <= self.bytes.len() - self.pos)
            .ok_or(self.error_at(start, DecodeReason::Truncated))
    }

    fn string(&mut self) -> Result<String, DecodeError> {
        let n = self.len()?;
        let start = self.pos;
        let bytes = self.take(n)?;
        String::from_utf8(bytes.to_vec()).map_err(|_| self.error_at(start, DecodeReason::Utf8))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Catalogue {
        Catalogue {
            generated_at: 1_766_300_000,
            index_etag: Some("\"abc\"".into()),
            origins: vec![Origin {
                name: "leanprover/lean4".into(),
                url_template: "https://x/{tag}/lean-{version}-{platform}.tar.zst".into(),
                releases: vec![Release {
                    tag: "v4.37.1".into(),
                    version: "4.37.1".into(),
                    channel: Channel::Stable,
                    created_at: -5,
                    assets: vec![
                        Asset {
                            platform: Platform::Linux,
                            size: 661_235_214,
                            sha256: Some([7; 32]),
                            computed: false,
                            unpacked: Some(Unpacked {
                                size: u64::MAX,
                                entries: 18_000,
                                tree: [9; 32],
                            }),
                        },
                        Asset {
                            platform: Platform::DarwinAarch64,
                            size: 0,
                            sha256: Some([1; 32]),
                            computed: true,
                            unpacked: None,
                        },
                        Asset {
                            platform: Platform::Windows,
                            size: 12,
                            sha256: None,
                            computed: false,
                            unpacked: None,
                        },
                    ],
                }],
            }],
        }
    }

    #[test]
    fn round_trip() {
        let c = sample();
        let bytes = encode(&c);
        assert_eq!(decode(&bytes), Ok(c));
    }

    #[test]
    fn signed_numbers() {
        for n in [0, 1, -1, 63, -64, i64::MAX, i64::MIN] {
            let mut out = Vec::new();
            put_signed(&mut out, n);
            let mut r = Reader {
                bytes: &out,
                pos: 0,
            };
            assert_eq!(r.signed(), Ok(n));
        }
    }

    #[test]
    fn bad_data() {
        let bytes = encode(&sample());
        assert_eq!(decode(b"ZCA").unwrap_err().reason, DecodeReason::Truncated);
        assert_eq!(
            decode(b"XCAT\x01\0\0\0").unwrap_err().reason,
            DecodeReason::Magic
        );
        let mut newer = bytes.clone();
        newer[4] = 2;
        assert_eq!(decode(&newer).unwrap_err().reason, DecodeReason::Schema(2));
        for end in 8..bytes.len() {
            assert!(decode(&bytes[..end]).is_err(), "prefix of {end} bytes");
        }
        let mut long = bytes.clone();
        long.push(0);
        assert_eq!(decode(&long).unwrap_err().reason, DecodeReason::Trailing);
        let mut overflow = MAGIC.to_vec();
        overflow.extend_from_slice(&SCHEMA.to_le_bytes());
        overflow.extend_from_slice(&[0xff; 11]);
        assert_eq!(decode(&overflow).unwrap_err().reason, DecodeReason::Varint);
    }

    #[test]
    fn duplicate_release_is_invalid() {
        let mut c = sample();
        let r = c.origins[0].releases[0].clone();
        c.origins[0].releases.push(r);
        let err = decode(&encode(&c)).unwrap_err();
        assert!(matches!(err.reason, DecodeReason::Invalid(_)), "{err}");
    }

    #[test]
    fn text_dump() {
        let text = to_text(&sample());
        assert!(text.starts_with("zan-catalogue schema 1\ngenerated-at 1766300000\n"));
        assert!(text.contains("\n  release v4.37.1 4.37.1 stable -5\n"));
        let computed = format!("\n    darwin_aarch64 0 {} computed\n", "01".repeat(32));
        assert!(text.contains(&computed));
        assert!(text.ends_with("\n    windows 12 -\n"));
        assert!(text.contains(" unpacked 18446744073709551615 18000 "));
    }
}
