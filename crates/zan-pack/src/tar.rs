//! The headers of the tar file.
//!
//! Each header follows from the path, the size and the mode of the entry.
//! zan writes it, and the reader makes the same 512 bytes again and
//! compares them.

/// The size of a tar block in bytes.
pub(crate) const BLOCK: usize = 512;

/// The end of a tar file: two blocks of zeros.
pub(crate) const END: usize = 2 * BLOCK;

/// The longest path of an entry in bytes.
pub(crate) const MAX_PATH: usize = 100;

/// The largest size that 11 octal digits can hold.
pub(crate) const MAX_SIZE: u64 = (1 << 33) - 1;

/// The time of each entry: 1980-01-01, the first time that ZIP and FAT can
/// hold.
const MTIME: u64 = zan_fetch::MIN_MTIME;

/// The header of a regular file. `path` has at most [`MAX_PATH`] bytes and
/// `size` is at most [`MAX_SIZE`].
pub(crate) fn header(path: &str, size: u64, mode: u32) -> [u8; BLOCK] {
    debug_assert!(path.len() <= MAX_PATH && size <= MAX_SIZE);
    let mut block = [0u8; BLOCK];
    let mut put = |at: usize, bytes: &[u8]| block[at..at + bytes.len()].copy_from_slice(bytes);
    put(0, path.as_bytes());
    put(100, format!("{mode:07o}").as_bytes());
    // The owner and the group are 0.
    put(108, b"0000000");
    put(116, b"0000000");
    put(124, format!("{size:011o}").as_bytes());
    put(136, format!("{MTIME:011o}").as_bytes());
    put(148, b"        ");
    put(156, b"0");
    put(257, b"ustar\x0000");
    let sum: u32 = block.iter().map(|&b| u32::from(b)).sum();
    block[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
    block
}

/// The size field of a header, if it is as [`header`] writes it.
pub(crate) fn size_field(block: &[u8; BLOCK]) -> Option<u64> {
    let digits = std::str::from_utf8(&block[124..135]).ok()?;
    digits
        .bytes()
        .all(|b| matches!(b, b'0'..=b'7'))
        .then(|| u64::from_str_radix(digits, 8).ok())
        .flatten()
}

/// The number of zero bytes after `size` bytes of data.
pub(crate) const fn padding(size: u64) -> u64 {
    size.next_multiple_of(BLOCK as u64) - size
}

/// The bytes that an entry with `size` bytes of data takes in the tar file.
pub const fn packed_size(size: u64) -> u64 {
    BLOCK as u64 + size.next_multiple_of(BLOCK as u64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use zan_fetch::tar::{Kind, Reader};

    /// The strict reader of zan-fetch reads what this module writes.
    #[test]
    fn another_reader_agrees() {
        let path = "a".repeat(MAX_PATH);
        let mut tar = header(&path, 3, 0o755).to_vec();
        tar.extend_from_slice(b"abc");
        tar.resize(tar.len() + usize::try_from(padding(3)).unwrap() + END, 0);
        let mut reader = Reader::new(&tar[..]);
        let entry = reader.next_entry().unwrap().unwrap();
        assert_eq!(
            (&*entry.path, entry.kind, entry.size, entry.mode),
            (&*path, Kind::File, 3, 0o755)
        );
        assert_eq!(u64::try_from(entry.mtime).unwrap(), MTIME);
        assert_eq!(entry.offset + packed_size(3), 1024);
        assert!(reader.next_entry().unwrap().is_none());
    }

    #[test]
    fn the_size_field_reads_back() {
        for size in [0, 1, 511, 512, MAX_SIZE] {
            assert_eq!(size_field(&header("p", size, 0o644)), Some(size));
        }
        let mut block = header("p", 8, 0o644);
        block[124] = 0x80;
        assert_eq!(size_field(&block), None);
        assert_eq!(size_field(&[0; BLOCK]), None);
    }

    #[test]
    fn paddings() {
        assert_eq!([0, 1, 512, 513].map(padding), [0, 511, 0, 511]);
        assert_eq!([0, 1, 512, 513].map(packed_size), [512, 1024, 1024, 1536]);
    }
}
