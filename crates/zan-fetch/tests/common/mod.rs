//! A small tar writer for tests. It can write archives that are not valid,
//! so that the tests can feed hostile input to the reader.

#![allow(dead_code, unreachable_pub, clippy::needless_pass_by_value)]

pub const BLOCK: usize = 512;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Magic {
    Posix,
    Gnu,
    V7,
}

/// One entry. `size` is the declared size. It is the data length by default.
#[derive(Debug, Clone)]
pub struct Entry {
    pub name: Vec<u8>,
    pub prefix: Vec<u8>,
    pub typ: u8,
    pub mode: u32,
    pub mtime: u64,
    pub size: Option<u64>,
    pub data: Vec<u8>,
    pub link: Vec<u8>,
    pub magic: Magic,
    pub bad_checksum: bool,
}

impl Entry {
    pub fn new(name: impl AsRef<[u8]>, typ: u8) -> Self {
        Self {
            name: name.as_ref().to_vec(),
            prefix: Vec::new(),
            typ,
            mode: 0o644,
            mtime: 1_700_000_000,
            size: None,
            data: Vec::new(),
            link: Vec::new(),
            magic: Magic::Posix,
            bad_checksum: false,
        }
    }

    pub fn file(name: impl AsRef<[u8]>, data: &[u8]) -> Self {
        Self {
            data: data.to_vec(),
            ..Self::new(name, b'0')
        }
    }

    pub fn dir(name: impl AsRef<[u8]>) -> Self {
        Self {
            mode: 0o755,
            ..Self::new(name, b'5')
        }
    }

    pub fn symlink(name: impl AsRef<[u8]>, target: impl AsRef<[u8]>) -> Self {
        Self {
            link: target.as_ref().to_vec(),
            mode: 0o777,
            ..Self::new(name, b'2')
        }
    }

    pub fn header(&self) -> [u8; BLOCK] {
        let mut h = [0u8; BLOCK];
        put(&mut h[0..100], &self.name);
        octal(&mut h[100..108], u64::from(self.mode));
        octal(&mut h[108..116], 0);
        octal(&mut h[116..124], 0);
        number(
            &mut h[124..136],
            self.size.unwrap_or(self.data.len() as u64),
        );
        number(&mut h[136..148], self.mtime);
        h[156] = self.typ;
        put(&mut h[157..257], &self.link);
        match self.magic {
            Magic::Posix => {
                h[257..263].copy_from_slice(b"ustar\0");
                h[263..265].copy_from_slice(b"00");
                put(&mut h[345..500], &self.prefix);
            }
            Magic::Gnu => h[257..265].copy_from_slice(b"ustar  \0"),
            Magic::V7 => {}
        }
        if self.magic != Magic::V7 {
            put(&mut h[265..297], b"root");
            put(&mut h[297..329], b"root");
        }
        fix_checksum(&mut h);
        if self.bad_checksum {
            h[150] = if h[150] == b'7' { b'6' } else { h[150] + 1 };
        }
        h
    }
}

/// Write the checksum of a header block.
pub fn fix_checksum(h: &mut [u8; BLOCK]) {
    h[148..156].fill(b' ');
    let sum: u64 = h.iter().map(|&b| u64::from(b)).sum();
    let text = format!("{sum:06o}\0 ");
    h[148..156].copy_from_slice(text.as_bytes());
}

fn put(field: &mut [u8], value: &[u8]) {
    assert!(value.len() <= field.len(), "value does not fit the field");
    field[..value.len()].copy_from_slice(value);
}

fn octal(field: &mut [u8], value: u64) {
    let width = field.len() - 1;
    let text = format!("{value:0width$o}");
    assert!(text.len() <= width, "value does not fit the field");
    field[..width].copy_from_slice(text.as_bytes());
    field[width] = 0;
}

/// Write octal, or GNU base-256 when the value is too large.
fn number(field: &mut [u8], value: u64) {
    if value < 1 << (3 * (field.len() - 1)) {
        octal(field, value);
    } else {
        field.fill(0);
        field[0] = 0x80;
        let bytes = value.to_be_bytes();
        let n = field.len();
        field[n - 8..].copy_from_slice(&bytes);
    }
}

/// One PAX record with the correct length prefix.
pub fn pax_record(key: &str, value: &[u8]) -> Vec<u8> {
    let body = key.len() + value.len() + 3;
    let mut len = body + 1;
    while len != body + len.to_string().len() {
        len = body + len.to_string().len();
    }
    let mut record = format!("{len} {key}=").into_bytes();
    record.extend_from_slice(value);
    record.push(b'\n');
    assert_eq!(record.len(), len);
    record
}

#[derive(Debug, Default, Clone)]
pub struct Tar {
    pub buf: Vec<u8>,
}

impl Tar {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn entry(mut self, entry: Entry) -> Self {
        self.buf.extend_from_slice(&entry.header());
        self.buf.extend_from_slice(&entry.data);
        let pad = (BLOCK - entry.data.len() % BLOCK) % BLOCK;
        self.buf.extend(std::iter::repeat_n(0, pad));
        self
    }

    pub fn file(self, name: &str, data: &[u8]) -> Self {
        self.entry(Entry::file(name, data))
    }

    pub fn exe(self, name: &str, data: &[u8]) -> Self {
        self.entry(Entry {
            mode: 0o755,
            ..Entry::file(name, data)
        })
    }

    pub fn dir(self, name: &str) -> Self {
        self.entry(Entry::dir(name))
    }

    pub fn symlink(self, name: &str, target: &str) -> Self {
        self.entry(Entry::symlink(name, target))
    }

    pub fn of_type(self, name: &str, typ: u8) -> Self {
        self.entry(Entry::new(name, typ))
    }

    /// A PAX extended header for the next entry.
    pub fn pax(self, records: &[(&str, &[u8])]) -> Self {
        let data: Vec<u8> = records.iter().flat_map(|(k, v)| pax_record(k, v)).collect();
        self.pax_raw(b'x', data)
    }

    /// A PAX header with raw data.
    pub fn pax_raw(self, typ: u8, data: Vec<u8>) -> Self {
        self.entry(Entry {
            data,
            ..Entry::new("PaxHeaders/entry", typ)
        })
    }

    /// A GNU long name (`L`) or long link (`K`) header.
    pub fn gnu_long(self, typ: u8, value: &[u8]) -> Self {
        let mut data = value.to_vec();
        data.push(0);
        self.entry(Entry {
            data,
            magic: Magic::Gnu,
            ..Entry::new("././@LongLink", typ)
        })
    }

    pub fn raw(mut self, bytes: &[u8]) -> Self {
        self.buf.extend_from_slice(bytes);
        self
    }

    /// The archive with the end marker, padded to a 10 KiB record.
    pub fn finish(mut self) -> Vec<u8> {
        self.buf.extend_from_slice(&[0u8; 2 * BLOCK]);
        let pad = (10240 - self.buf.len() % 10240) % 10240;
        self.buf.extend(std::iter::repeat_n(0, pad));
        self.buf
    }

    /// The archive without the end marker.
    pub fn unterminated(self) -> Vec<u8> {
        self.buf
    }
}

/// Compress with zstd at level 3.
pub fn zstd(data: &[u8]) -> Vec<u8> {
    zstd::encode_all(data, 3).unwrap()
}

/// A zstd frame header that asks for a 2 GiB window, then one empty block.
pub fn zstd_huge_window() -> Vec<u8> {
    // Frame header descriptor 0: no checksum, no dictionary, no content
    // size, not a single segment. Window descriptor 0xA8: exponent 21, so
    // the window log is 31. Then an empty raw block that is the last block.
    vec![0x28, 0xB5, 0x2F, 0xFD, 0x00, 0xA8, 0x01, 0x00, 0x00]
}
