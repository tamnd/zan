//! A strict reader for tar archives.
//!
//! The reader accepts the POSIX ustar format, PAX extended headers and GNU
//! long names. It checks the checksum of each header and it rejects each
//! entry type that zan does not install. It does not write to the disk. The
//! path rules are in [`crate::rules`].

use std::fmt;
use std::io::{self, Read};

/// The size of one tar block in bytes.
pub const BLOCK_SIZE: usize = 512;

/// The maximum length of an entry path or a symlink target in bytes.
pub const MAX_PATH: usize = 4096;

/// The maximum size of a PAX extended header in bytes.
pub const MAX_PAX_SIZE: u64 = 1 << 20;

/// The maximum number of zero bytes that can follow the end marker.
///
/// GNU tar pads the archive to a full record of 10 KiB. A larger tail of
/// zeros is not normal, and a hostile archive can use it to burn CPU time.
pub const MAX_TRAILING_ZEROS: u64 = 1 << 20;

/// The kind of an entry that zan installs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Kind {
    /// A regular file.
    File,
    /// A directory.
    Dir,
    /// A symbolic link.
    Symlink,
}

/// The header of one entry, after PAX and GNU extensions are applied.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Header {
    /// The full path as it is in the archive.
    pub path: String,
    /// The kind of the entry.
    pub kind: Kind,
    /// The size of the data in bytes. It is 0 for directories and symlinks.
    pub size: u64,
    /// The mode bits from the header.
    pub mode: u32,
    /// The modification time in seconds since the Unix epoch.
    pub mtime: i64,
    /// The target of a symlink.
    pub link: Option<String>,
    /// The offset of the header block in the uncompressed archive.
    pub offset: u64,
}

impl Header {
    /// Tell if one of the execute bits is set.
    pub fn is_executable(&self) -> bool {
        self.mode & 0o111 != 0
    }
}

/// An archive that is not a valid tar file, or that zan does not accept.
#[derive(Debug)]
pub struct TarError {
    offset: u64,
    kind: TarErrorKind,
}

/// The reason for a [`TarError`].
#[derive(Debug)]
#[non_exhaustive]
pub enum TarErrorKind {
    /// The archive ends before the end marker or in the middle of an entry.
    Truncated,
    /// The checksum of a header is not correct.
    BadChecksum,
    /// A header is not in the ustar or GNU format.
    BadMagic,
    /// A numeric field of a header is not valid.
    BadNumber(&'static str),
    /// The entry type is one that zan does not install.
    Unsupported(&'static str),
    /// An entry path or a symlink target is not valid.
    BadPath(&'static str),
    /// A PAX extended header is not valid.
    BadPax(&'static str),
    /// A directory or a symlink has data.
    NonZeroSize,
    /// A symlink has no target.
    MissingLink,
    /// An extended header is not followed by an entry.
    DanglingExtension,
    /// The archive has data after the end marker.
    TrailingData,
    /// The underlying reader failed.
    Io(io::Error),
}

impl TarError {
    pub(crate) fn new(offset: u64, kind: TarErrorKind) -> Self {
        Self { offset, kind }
    }

    /// The offset in the uncompressed archive where the problem is.
    pub fn offset(&self) -> u64 {
        self.offset
    }

    /// The reason.
    pub fn kind(&self) -> &TarErrorKind {
        &self.kind
    }

    pub(crate) fn into_kind(self) -> TarErrorKind {
        self.kind
    }
}

impl fmt::Display for TarErrorKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TarErrorKind::Truncated => f.write_str("the archive ends before the end marker"),
            TarErrorKind::BadChecksum => f.write_str("a header has a bad checksum"),
            TarErrorKind::BadMagic => f.write_str("a header is not in the ustar or GNU format"),
            TarErrorKind::BadNumber(field) => {
                write!(f, "the {field} field of a header is not a valid number")
            }
            TarErrorKind::Unsupported(what) => {
                write!(
                    f,
                    "the archive has a {what} entry, and zan does not install it"
                )
            }
            TarErrorKind::BadPath(why) => write!(f, "an entry path {why}"),
            TarErrorKind::BadPax(why) => write!(f, "a PAX header {why}"),
            TarErrorKind::NonZeroSize => f.write_str("a directory or symlink entry has data"),
            TarErrorKind::MissingLink => f.write_str("a symlink entry has no target"),
            TarErrorKind::DanglingExtension => {
                f.write_str("an extended header is not followed by an entry")
            }
            TarErrorKind::TrailingData => f.write_str("the archive has data after the end marker"),
            TarErrorKind::Io(_) => f.write_str("failed to read the archive"),
        }
    }
}

impl fmt::Display for TarError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} (at byte {})", self.kind, self.offset)
    }
}

impl std::error::Error for TarError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match &self.kind {
            TarErrorKind::Io(e) => Some(e),
            _ => None,
        }
    }
}

/// The format of a header, from its magic field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Format {
    Posix,
    Gnu,
}

/// The values that PAX and GNU headers set for the next entry.
#[derive(Debug, Default)]
struct Extensions {
    pending: bool,
    pax_path: Option<Vec<u8>>,
    pax_link: Option<Vec<u8>>,
    pax_size: Option<u64>,
    pax_mtime: Option<i64>,
    gnu_name: Option<Vec<u8>>,
    gnu_link: Option<Vec<u8>>,
}

/// A streaming reader of tar entries.
///
/// Call [`Reader::next_entry`] to get each header, and [`Reader::data`] to
/// read the data of the current entry. Data that the caller does not read is
/// skipped. After the end marker, the reader reads the input to the end and
/// makes sure that only zeros follow.
#[derive(Debug)]
pub struct Reader<R> {
    inner: R,
    offset: u64,
    remaining: u64,
    padding: u64,
    done: bool,
}

impl<R: Read> Reader<R> {
    /// Make a reader.
    pub fn new(inner: R) -> Self {
        Self {
            inner,
            offset: 0,
            remaining: 0,
            padding: 0,
            done: false,
        }
    }

    /// The number of bytes that the reader consumed.
    pub fn offset(&self) -> u64 {
        self.offset
    }

    /// Get the underlying reader back.
    pub fn into_inner(self) -> R {
        self.inner
    }

    /// A reader for the data of the current entry.
    pub fn data(&mut self) -> Data<'_, R> {
        Data { reader: self }
    }

    /// Read the next entry header. Returns `None` after the end marker.
    pub fn next_entry(&mut self) -> Result<Option<Header>, TarError> {
        if self.done {
            return Ok(None);
        }
        let rest = self.remaining + self.padding;
        self.remaining = 0;
        self.padding = 0;
        self.skip(rest)?;

        let mut ext = Extensions::default();
        loop {
            let offset = self.offset;
            let mut block = [0u8; BLOCK_SIZE];
            if !self.fill(&mut block)? {
                let kind = if ext.pending {
                    TarErrorKind::DanglingExtension
                } else {
                    TarErrorKind::Truncated
                };
                return Err(TarError::new(offset, kind));
            }
            if is_zero(&block) {
                if ext.pending {
                    return Err(TarError::new(offset, TarErrorKind::DanglingExtension));
                }
                self.finish()?;
                return Ok(None);
            }
            let at = |kind| TarError::new(offset, kind);
            let format = check_header(&block).map_err(at)?;
            let size = parse_number(&block[124..136], "size").map_err(at)?;
            match block[156] {
                b'x' => {
                    let data = self.payload(size, MAX_PAX_SIZE, || {
                        TarErrorKind::BadPax("is larger than 1 MiB")
                    })?;
                    parse_pax(&data, |key, value| ext.apply_pax(key, value)).map_err(at)?;
                    ext.pending = true;
                }
                b'g' => {
                    // Global headers are checked but not applied.
                    let data = self.payload(size, MAX_PAX_SIZE, || {
                        TarErrorKind::BadPax("is larger than 1 MiB")
                    })?;
                    parse_pax(&data, |_, _| Ok(())).map_err(at)?;
                }
                typ @ (b'L' | b'K') => {
                    let data = self.payload(size, MAX_PATH as u64 + 1, || {
                        TarErrorKind::BadPath("is longer than 4096 bytes")
                    })?;
                    let value = trim_nul(&data).to_vec();
                    if typ == b'L' {
                        ext.gnu_name = Some(value);
                    } else {
                        ext.gnu_link = Some(value);
                    }
                    ext.pending = true;
                }
                typ @ (b'0' | 0 | b'5' | b'2') => {
                    return self.entry(&block, format, typ, size, ext, offset).map(Some);
                }
                typ => return Err(at(TarErrorKind::Unsupported(type_name(typ)))),
            }
        }
    }

    fn entry(
        &mut self,
        block: &[u8; BLOCK_SIZE],
        format: Format,
        typ: u8,
        size: u64,
        ext: Extensions,
        offset: u64,
    ) -> Result<Header, TarError> {
        let at = |kind| TarError::new(offset, kind);
        let kind = match typ {
            b'5' => Kind::Dir,
            b'2' => Kind::Symlink,
            _ => Kind::File,
        };
        let size = ext.pax_size.unwrap_or(size);
        if kind != Kind::File && size != 0 {
            return Err(at(TarErrorKind::NonZeroSize));
        }
        let path = match ext.pax_path.or(ext.gnu_name) {
            Some(path) => path,
            None => ustar_name(block, format),
        };
        let path = to_path(path).map_err(at)?;
        let link = if kind == Kind::Symlink {
            let link = match ext.pax_link.or(ext.gnu_link) {
                Some(link) => link,
                None => cstr(&block[157..257]).to_vec(),
            };
            if link.is_empty() {
                return Err(at(TarErrorKind::MissingLink));
            }
            Some(to_path(link).map_err(at)?)
        } else {
            None
        };
        let mode = parse_number(&block[100..108], "mode").map_err(at)?;
        let mode = u32::try_from(mode & 0o7777).unwrap_or(0);
        let mtime = if let Some(mtime) = ext.pax_mtime {
            mtime
        } else {
            let mtime = parse_number(&block[136..148], "mtime").map_err(at)?;
            i64::try_from(mtime).map_err(|_| at(TarErrorKind::BadNumber("mtime")))?
        };
        self.remaining = size;
        self.padding = padding(size);
        Ok(Header {
            path,
            kind,
            size,
            mode,
            mtime,
            link,
            offset,
        })
    }

    /// Read the end of the archive: a second zero block, then only zeros.
    fn finish(&mut self) -> Result<(), TarError> {
        self.done = true;
        let offset = self.offset;
        let mut block = [0u8; BLOCK_SIZE];
        if !self.fill(&mut block)? {
            return Err(TarError::new(offset, TarErrorKind::Truncated));
        }
        if !is_zero(&block) {
            return Err(TarError::new(offset, TarErrorKind::TrailingData));
        }
        let mut tail = 0u64;
        let mut buf = [0u8; 8192];
        loop {
            let n = match self.inner.read(&mut buf) {
                Ok(0) => return Ok(()),
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(self.io_error(e)),
            };
            let offset = self.offset;
            self.offset += n as u64;
            tail += n as u64;
            if !is_zero(&buf[..n]) || tail > MAX_TRAILING_ZEROS {
                return Err(TarError::new(offset, TarErrorKind::TrailingData));
            }
        }
    }

    /// Read the data of an extension header and skip its padding.
    fn payload(
        &mut self,
        size: u64,
        max: u64,
        too_large: impl FnOnce() -> TarErrorKind,
    ) -> Result<Vec<u8>, TarError> {
        if size > max {
            return Err(TarError::new(self.offset, too_large()));
        }
        let mut data = vec![0u8; usize::try_from(size).unwrap_or(usize::MAX)];
        if !data.is_empty() && !self.fill(&mut data)? {
            return Err(TarError::new(self.offset, TarErrorKind::Truncated));
        }
        self.skip(padding(size))?;
        Ok(data)
    }

    /// Fill `buf` completely. Returns `false` at a clean end of input.
    fn fill(&mut self, buf: &mut [u8]) -> Result<bool, TarError> {
        let start = self.offset;
        let mut filled = 0;
        while filled < buf.len() {
            match self.inner.read(&mut buf[filled..]) {
                Ok(0) => break,
                Ok(n) => filled += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => {
                    self.offset += filled as u64;
                    return Err(self.io_error(e));
                }
            }
        }
        self.offset += filled as u64;
        if filled == 0 {
            Ok(false)
        } else if filled < buf.len() {
            Err(TarError::new(start, TarErrorKind::Truncated))
        } else {
            Ok(true)
        }
    }

    fn skip(&mut self, mut n: u64) -> Result<(), TarError> {
        let mut buf = [0u8; 8192];
        while n > 0 {
            let want = usize::try_from(n).map_or(buf.len(), |n| n.min(buf.len()));
            if !self.fill(&mut buf[..want])? {
                return Err(TarError::new(self.offset, TarErrorKind::Truncated));
            }
            n -= want as u64;
        }
        Ok(())
    }

    fn io_error(&self, e: io::Error) -> TarError {
        let kind = if e.kind() == io::ErrorKind::UnexpectedEof {
            TarErrorKind::Truncated
        } else {
            TarErrorKind::Io(e)
        };
        TarError::new(self.offset, kind)
    }
}

/// A reader for the data of the current entry.
///
/// A truncated archive gives an error of kind [`io::ErrorKind::UnexpectedEof`].
#[derive(Debug)]
pub struct Data<'a, R> {
    reader: &'a mut Reader<R>,
}

impl<R: Read> Read for Data<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let r = &mut *self.reader;
        if r.remaining == 0 || buf.is_empty() {
            return Ok(0);
        }
        let want = usize::try_from(r.remaining).map_or(buf.len(), |n| n.min(buf.len()));
        let n = r.inner.read(&mut buf[..want])?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "the archive ends in the middle of an entry",
            ));
        }
        r.remaining -= n as u64;
        r.offset += n as u64;
        Ok(n)
    }
}

impl Extensions {
    fn apply_pax(&mut self, key: &[u8], value: &[u8]) -> Result<(), TarErrorKind> {
        // An empty value removes the key.
        let set = (!value.is_empty()).then(|| value.to_vec());
        match key {
            b"path" => self.pax_path = set,
            b"linkpath" => self.pax_link = set,
            b"size" => {
                self.pax_size = match set {
                    Some(v) => {
                        Some(parse_decimal(&v).ok_or(TarErrorKind::BadPax("has a bad size"))?)
                    }
                    None => None,
                };
            }
            b"mtime" => {
                self.pax_mtime = match set {
                    Some(v) => {
                        Some(parse_pax_time(&v).ok_or(TarErrorKind::BadPax("has a bad mtime"))?)
                    }
                    None => None,
                };
            }
            // Every other key is ignored, and extended attributes are never
            // applied. This includes uid, gid, uname and gname.
            _ => {}
        }
        Ok(())
    }
}

/// Split a PAX header into records and call `f` with each key and value.
fn parse_pax(
    data: &[u8],
    mut f: impl FnMut(&[u8], &[u8]) -> Result<(), TarErrorKind>,
) -> Result<(), TarErrorKind> {
    let mut rest = data;
    while !rest.is_empty() {
        let space = rest
            .iter()
            .position(|&b| b == b' ')
            .ok_or(TarErrorKind::BadPax("has a record without a length"))?;
        let len = parse_decimal(&rest[..space])
            .and_then(|n| usize::try_from(n).ok())
            .filter(|&n| n > space + 1 && n <= rest.len())
            .ok_or(TarErrorKind::BadPax("has a record with a bad length"))?;
        let record = rest[space + 1..len]
            .strip_suffix(b"\n")
            .ok_or(TarErrorKind::BadPax(
                "has a record that does not end with a new line",
            ))?;
        let eq = record
            .iter()
            .position(|&b| b == b'=')
            .ok_or(TarErrorKind::BadPax("has a record without a key"))?;
        f(&record[..eq], &record[eq + 1..])?;
        rest = &rest[len..];
    }
    Ok(())
}

/// Check the checksum and the magic of a header block.
fn check_header(block: &[u8; BLOCK_SIZE]) -> Result<Format, TarErrorKind> {
    let stored = parse_octal(&block[148..156]).ok_or(TarErrorKind::BadChecksum)?;
    let computed: u64 = block
        .iter()
        .enumerate()
        .map(|(i, &b)| {
            if (148..156).contains(&i) {
                u64::from(b' ')
            } else {
                u64::from(b)
            }
        })
        .sum();
    if stored != computed {
        return Err(TarErrorKind::BadChecksum);
    }
    if &block[257..263] == b"ustar\0" && &block[263..265] == b"00" {
        Ok(Format::Posix)
    } else if &block[257..265] == b"ustar  \0" {
        Ok(Format::Gnu)
    } else {
        Err(TarErrorKind::BadMagic)
    }
}

/// The entry name from the ustar fields.
fn ustar_name(block: &[u8; BLOCK_SIZE], format: Format) -> Vec<u8> {
    let name = cstr(&block[0..100]);
    let prefix = if format == Format::Posix {
        cstr(&block[345..500])
    } else {
        &[]
    };
    if prefix.is_empty() {
        name.to_vec()
    } else {
        let mut path = prefix.to_vec();
        path.push(b'/');
        path.extend_from_slice(name);
        path
    }
}

/// Check that a path is valid UTF-8, has no NUL and is not too long.
fn to_path(bytes: Vec<u8>) -> Result<String, TarErrorKind> {
    if bytes.is_empty() {
        return Err(TarErrorKind::BadPath("is empty"));
    }
    if bytes.len() > MAX_PATH {
        return Err(TarErrorKind::BadPath("is longer than 4096 bytes"));
    }
    if bytes.contains(&0) {
        return Err(TarErrorKind::BadPath("contains a NUL byte"));
    }
    String::from_utf8(bytes).map_err(|_| TarErrorKind::BadPath("is not valid UTF-8"))
}

/// Parse a numeric header field: octal, or GNU base-256 for large values.
fn parse_number(field: &[u8], name: &'static str) -> Result<u64, TarErrorKind> {
    if field[0] & 0x80 != 0 {
        if field[0] & 0x40 != 0 {
            // A negative base-256 number.
            return Err(TarErrorKind::BadNumber(name));
        }
        let mut value = u64::from(field[0] & 0x3f);
        for &b in &field[1..] {
            value = value
                .checked_mul(256)
                .and_then(|v| v.checked_add(u64::from(b)))
                .ok_or(TarErrorKind::BadNumber(name))?;
        }
        return Ok(value);
    }
    parse_octal(field).ok_or(TarErrorKind::BadNumber(name))
}

/// Parse an octal field: optional spaces, digits, then only NUL or spaces.
fn parse_octal(field: &[u8]) -> Option<u64> {
    let start = field.iter().position(|&b| b != b' ')?;
    let digits = field[start..]
        .iter()
        .take_while(|b| (b'0'..=b'7').contains(b))
        .count();
    if digits == 0 {
        return None;
    }
    let end = start + digits;
    if !field[end..].iter().all(|&b| b == 0 || b == b' ') {
        return None;
    }
    field[start..end].iter().try_fold(0u64, |acc, &b| {
        acc.checked_mul(8)?.checked_add(u64::from(b - b'0'))
    })
}

/// Parse ASCII decimal digits. There must be at least one digit.
fn parse_decimal(bytes: &[u8]) -> Option<u64> {
    if bytes.is_empty() || !bytes.iter().all(u8::is_ascii_digit) {
        return None;
    }
    bytes.iter().try_fold(0u64, |acc, &b| {
        acc.checked_mul(10)?.checked_add(u64::from(b - b'0'))
    })
}

/// Parse a PAX time such as `1700000000.123456789` to whole seconds.
fn parse_pax_time(bytes: &[u8]) -> Option<i64> {
    let (negative, bytes) = match bytes.strip_prefix(b"-") {
        Some(rest) => (true, rest),
        None => (false, bytes),
    };
    let (whole, fraction) = match bytes.iter().position(|&b| b == b'.') {
        Some(dot) => (&bytes[..dot], &bytes[dot + 1..]),
        None => (bytes, &[][..]),
    };
    if !fraction.iter().all(u8::is_ascii_digit) {
        return None;
    }
    let whole = i64::try_from(parse_decimal(whole)?).ok()?;
    Some(if negative { -whole } else { whole })
}

/// The bytes before the first NUL.
fn cstr(field: &[u8]) -> &[u8] {
    let end = field.iter().position(|&b| b == 0).unwrap_or(field.len());
    &field[..end]
}

/// The bytes without trailing NULs.
fn trim_nul(data: &[u8]) -> &[u8] {
    let end = data.iter().rposition(|&b| b != 0).map_or(0, |i| i + 1);
    &data[..end]
}

fn is_zero(bytes: &[u8]) -> bool {
    bytes.iter().all(|&b| b == 0)
}

/// The number of padding bytes after `size` bytes of data.
fn padding(size: u64) -> u64 {
    let block = BLOCK_SIZE as u64;
    (block - size % block) % block
}

/// A name for an entry type that zan does not install.
fn type_name(typ: u8) -> &'static str {
    match typ {
        b'1' => "hard link",
        b'3' => "character device",
        b'4' => "block device",
        b'6' => "FIFO",
        b'7' => "contiguous file",
        b'S' => "GNU sparse file",
        b'D' => "GNU directory dump",
        b'M' => "GNU multivolume",
        b'V' => "GNU volume label",
        _ => "unknown type",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn octal_fields() {
        assert_eq!(parse_octal(b"0000644\0"), Some(0o644));
        assert_eq!(parse_octal(b"   644 \0"), Some(0o644));
        assert_eq!(parse_octal(b"\0\0\0\0"), None);
        assert_eq!(parse_octal(b"64 4\0"), None);
        assert_eq!(parse_octal(b"0009\0"), None);
    }

    #[test]
    fn base256_fields() {
        let mut field = [0u8; 12];
        field[0] = 0x80;
        field[11] = 1;
        field[10] = 2;
        assert_eq!(parse_number(&field, "size").unwrap(), 513);
        field[0] = 0xff;
        assert!(parse_number(&field, "size").is_err());
    }

    #[test]
    fn pax_times() {
        assert_eq!(parse_pax_time(b"1700000000.5"), Some(1_700_000_000));
        assert_eq!(parse_pax_time(b"-5"), Some(-5));
        assert_eq!(parse_pax_time(b"1.x"), None);
        assert_eq!(parse_pax_time(b""), None);
    }

    #[test]
    fn padding_sizes() {
        assert_eq!(padding(0), 0);
        assert_eq!(padding(1), 511);
        assert_eq!(padding(512), 0);
        assert_eq!(padding(513), 511);
    }
}
