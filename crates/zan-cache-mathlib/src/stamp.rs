//! The stamp of a file: what `stat` says about it.
//!
//! A write to a file changes its size or its times. A file that is put in
//! place with a rename has a new inode. So two equal stamps mean that the
//! file is very probably the same. This is what Git does with its index.

use std::fs::Metadata;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// The time after a change in which a new change can get the same time.
/// The kernel takes file times from a clock that moves in steps of up to
/// 10 ms, so zan does not trust a stamp that is younger than this.
pub(crate) const RACY: Duration = Duration::from_millis(50);

/// What `stat` says about a path, or that the path does not exist.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Stamp {
    /// [`Stamp::ABSENT`], [`Stamp::FILE`], [`Stamp::DIR`], [`Stamp::OTHER`]
    /// or [`Stamp::RACY`].
    kind: u64,
    size: u64,
    /// The modification time in nanoseconds after 1970.
    mtime: u64,
    /// The status change time in nanoseconds after 1970. It is 0 on Windows.
    ctime: u64,
    ino: u64,
    dev: u64,
}

impl Stamp {
    const ABSENT: u64 = 0;
    const FILE: u64 = 1;
    const DIR: u64 = 2;
    const OTHER: u64 = 3;
    /// A stamp that was too young to trust. It is equal to no stamp that
    /// [`Stamp::of`] gives.
    const RACY: u64 = 4;

    /// The size of a stamp in the record.
    pub(crate) const BYTES: usize = 48;

    /// The stamp of `path`. It follows symbolic links, as reading the file
    /// does.
    pub(crate) fn of(path: &Path) -> Stamp {
        std::fs::metadata(path).map_or_else(|_| Stamp::default(), |meta| Stamp::from_meta(&meta))
    }

    fn from_meta(meta: &Metadata) -> Stamp {
        let kind = if meta.is_file() {
            Stamp::FILE
        } else if meta.is_dir() {
            Stamp::DIR
        } else {
            Stamp::OTHER
        };
        let mtime = meta.modified().map_or(0, nanos);
        let (ctime, ino, dev) = unix_parts(meta);
        Stamp {
            kind,
            size: meta.len(),
            mtime,
            ctime,
            ino,
            dev,
        }
    }

    /// The path exists.
    pub(crate) fn exists(&self) -> bool {
        self.kind != Stamp::ABSENT
    }

    /// The stamp, or a racy stamp if the file changed less than [`RACY`]
    /// before `now`. A change after `now` could then keep the same times.
    pub(crate) fn trusted(self, now: SystemTime) -> Stamp {
        let limit = nanos(now).saturating_sub(u64::try_from(RACY.as_nanos()).unwrap_or(u64::MAX));
        if self.exists() && (self.mtime >= limit || self.ctime >= limit) {
            Stamp {
                kind: Stamp::RACY,
                ..self
            }
        } else {
            self
        }
    }

    /// The stamp as bytes, little endian.
    pub(crate) fn to_bytes(self) -> [u8; Stamp::BYTES] {
        let mut bytes = [0u8; Stamp::BYTES];
        let words = [
            self.kind, self.size, self.mtime, self.ctime, self.ino, self.dev,
        ];
        for (chunk, word) in bytes.as_chunks_mut::<8>().0.iter_mut().zip(words) {
            chunk.copy_from_slice(&word.to_le_bytes());
        }
        bytes
    }

    /// The stamp from [`Stamp::to_bytes`].
    pub(crate) fn from_bytes(bytes: &[u8; Stamp::BYTES]) -> Stamp {
        let mut words = [0u64; 6];
        for (word, chunk) in words.iter_mut().zip(bytes.as_chunks::<8>().0) {
            *word = u64::from_le_bytes(*chunk);
        }
        let [kind, size, mtime, ctime, ino, dev] = words;
        Stamp {
            kind,
            size,
            mtime,
            ctime,
            ino,
            dev,
        }
    }
}

/// The nanoseconds from 1970 to `time`, or 0 for a time before 1970.
fn nanos(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_nanos()).unwrap_or(u64::MAX))
}

/// The status change time, the inode and the device.
#[cfg(unix)]
fn unix_parts(meta: &Metadata) -> (u64, u64, u64) {
    use std::os::unix::fs::MetadataExt;
    let secs = u64::try_from(meta.ctime()).unwrap_or(0);
    let nsec = u64::try_from(meta.ctime_nsec()).unwrap_or(0);
    (
        secs.saturating_mul(1_000_000_000).saturating_add(nsec),
        meta.ino(),
        meta.dev(),
    )
}

/// Windows has no status change time and no inode in the standard library.
#[cfg(not(unix))]
fn unix_parts(_meta: &Metadata) -> (u64, u64, u64) {
    (0, 0, 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stamps_see_writes_and_absent_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a");
        assert_eq!(Stamp::of(&path), Stamp::default());
        assert!(!Stamp::of(&path).exists());
        std::fs::write(&path, b"one").unwrap();
        let first = Stamp::of(&path);
        assert!(first.exists());
        assert_eq!(Stamp::of(&path), first);
        std::fs::write(&path, b"three").unwrap();
        assert_ne!(Stamp::of(&path), first);
        assert_eq!(Stamp::from_bytes(&first.to_bytes()), first);
    }

    #[test]
    fn young_stamps_are_not_trusted() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a");
        std::fs::write(&path, b"one").unwrap();
        let stamp = Stamp::of(&path);
        let now = SystemTime::now();
        assert_ne!(stamp.trusted(now), stamp);
        assert_eq!(stamp.trusted(now + Duration::from_secs(1)), stamp);
        let absent = Stamp::default();
        assert_eq!(absent.trusted(now), absent);
    }
}
