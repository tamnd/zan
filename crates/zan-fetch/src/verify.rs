//! Hash and count the raw bytes of a download, and check what kind of data
//! it is before zan decodes it.

use std::fmt;
use std::io::{self, Read, Write};
use std::str::FromStr;

use sha2::Digest as _;

use crate::error::Error;

/// The first four bytes of a zstd frame.
pub const ZSTD_MAGIC: [u8; 4] = [0x28, 0xB5, 0x2F, 0xFD];

/// The largest zstd window that zan accepts: 2^27 bytes, which is 128 MiB.
pub const WINDOW_LOG_MAX: u32 = 27;

/// The number of bytes that [`sniff`] reads.
pub const SNIFF_SIZE: usize = 512;

/// A SHA-256 digest.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct Sha256(pub [u8; 32]);

impl Sha256 {
    /// The SHA-256 of `bytes`.
    pub fn of(bytes: &[u8]) -> Self {
        Self(sha2::Sha256::digest(bytes).into())
    }
}

impl fmt::Display for Sha256 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for b in self.0 {
            write!(f, "{b:02x}")?;
        }
        Ok(())
    }
}

impl fmt::Debug for Sha256 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Sha256({self})")
    }
}

/// A string that is not 64 hex digits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseSha256Error;

impl fmt::Display for ParseSha256Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a SHA-256 digest must be 64 hex digits")
    }
}

impl std::error::Error for ParseSha256Error {}

impl FromStr for Sha256 {
    type Err = ParseSha256Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let bytes = s.as_bytes();
        if bytes.len() != 64 {
            return Err(ParseSha256Error);
        }
        let mut out = [0u8; 32];
        for (i, pair) in bytes.as_chunks::<2>().0.iter().enumerate() {
            let hi = hex_value(pair[0]).ok_or(ParseSha256Error)?;
            let lo = hex_value(pair[1]).ok_or(ParseSha256Error)?;
            out[i] = hi << 4 | lo;
        }
        Ok(Self(out))
    }
}

fn hex_value(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// A reader that computes the SHA-256 and the size of all bytes that pass
/// through it.
///
/// With a limit, a read that goes past the limit fails, so a server cannot
/// send more data than the catalogue says.
#[derive(Debug)]
pub struct HashingReader<R> {
    inner: R,
    hasher: sha2::Sha256,
    count: u64,
    limit: Option<u64>,
    exceeded: bool,
}

impl<R: Read> HashingReader<R> {
    /// Make a reader. `limit` is the maximum number of bytes.
    pub fn new(inner: R, limit: Option<u64>) -> Self {
        Self {
            inner,
            hasher: sha2::Sha256::new(),
            count: 0,
            limit,
            exceeded: false,
        }
    }

    /// The number of bytes read so far.
    pub fn count(&self) -> u64 {
        self.count
    }

    /// Tell if the input went past the limit.
    pub fn exceeded(&self) -> bool {
        self.exceeded
    }

    /// The digest and the size of all bytes read.
    pub fn finish(self) -> (Sha256, u64) {
        (Sha256(self.hasher.finalize().into()), self.count)
    }
}

impl<R: Read> Read for HashingReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.hasher.update(&buf[..n]);
        self.count += n as u64;
        if let Some(limit) = self.limit
            && self.count > limit
        {
            self.exceeded = true;
            return Err(io::Error::other("the download is larger than expected"));
        }
        Ok(n)
    }
}

/// A writer that keeps only the SHA-256 of all bytes that it gets.
#[derive(Debug, Default)]
pub struct HashingWriter(sha2::Sha256);

impl HashingWriter {
    /// The digest of all bytes written.
    pub fn finish(self) -> Sha256 {
        Sha256(self.0.finalize().into())
    }
}

impl Write for HashingWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.update(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Read the first bytes of a download and check that it is a zstd stream.
///
/// Returns the bytes that were read, so that the caller can give them to the
/// decoder. An HTML page, such as the answer of a captive portal or a proxy,
/// gives [`Error::Html`].
pub fn sniff<R: Read>(input: &mut R) -> Result<Vec<u8>, Error> {
    let mut buf = vec![0u8; SNIFF_SIZE];
    let mut filled = 0;
    while filled < buf.len() {
        match input.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(Error::Read(e)),
        }
    }
    buf.truncate(filled);
    if buf.starts_with(&ZSTD_MAGIC) {
        return Ok(buf);
    }
    if looks_like_html(&buf) {
        return Err(Error::Html);
    }
    let start = buf
        .iter()
        .take(4)
        .map(|b| format!("{b:02x}"))
        .collect::<Vec<_>>()
        .join(" ");
    Err(Error::NotZstd { start })
}

/// Tell if data starts with `<` after an optional byte order mark and white space.
fn looks_like_html(data: &[u8]) -> bool {
    let data = data.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(data);
    data.iter().find(|b| !b.is_ascii_whitespace()) == Some(&b'<')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_digest() {
        let digest = Sha256::of(b"abc");
        assert_eq!(
            digest.to_string(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(digest.to_string().parse::<Sha256>(), Ok(digest));
        assert_eq!(
            digest.to_string().to_uppercase().parse::<Sha256>(),
            Ok(digest)
        );
        assert!("abc".parse::<Sha256>().is_err());
        assert!("g".repeat(64).parse::<Sha256>().is_err());
    }

    #[test]
    fn hashing_reader_counts_and_limits() {
        let mut r = HashingReader::new(&b"abc"[..], None);
        io::copy(&mut r, &mut io::sink()).unwrap();
        assert_eq!(r.finish(), (Sha256::of(b"abc"), 3));

        let mut r = HashingReader::new(&b"abcd"[..], Some(3));
        assert!(io::copy(&mut r, &mut io::sink()).is_err());
        assert!(r.exceeded());
    }

    #[test]
    fn html_detection() {
        assert!(looks_like_html(b"<!DOCTYPE html>"));
        assert!(looks_like_html(b"\xEF\xBB\xBF\r\n  <html>"));
        assert!(!looks_like_html(b"\x1f\x8b\x08"));
        assert!(!looks_like_html(b""));
    }
}
