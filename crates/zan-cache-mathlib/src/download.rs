//! Download one cache file into the cache directory.

use std::io::{self, Read, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use zan_fs::AtomicOptions;
use zan_http::{Client, ErrorKind};

use crate::error::Error;
use crate::location::Location;
use crate::unpack::is_ltar;

/// The largest cache file that zan accepts. The largest Mathlib file is
/// near 100 MiB.
pub const MAX_FILE_SIZE: u64 = 1 << 30;

/// The result of a download that did not fail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Fetched {
    /// zan wrote the file. It has this many bytes and came from the
    /// location with this index.
    Downloaded { bytes: u64, location: usize },
    /// No location has the file.
    Missing,
}

/// The number of first files that decide the order of the locations.
pub(crate) const PROBE: usize = 20;

/// The order in which zan asks the locations.
///
/// The locations from `late` on are the Azure server of old Mathlib
/// versions, which zan asks last. If none of the first [`PROBE`] files
/// comes from a location before `late`, zan asks the late locations first
/// for the other files. So a version that `cache.mathlib.org` does not
/// have costs about [`PROBE`] `404` replies, not one for each file. A file
/// that gave an error other than `404` does not count.
#[derive(Debug, Default)]
pub(crate) struct Order {
    late: usize,
    /// The files that came from a location, or that no location had.
    probed: AtomicUsize,
    /// One of them came from a location before `late`.
    early_hit: AtomicBool,
}

impl Order {
    /// The order for locations of which those from `late` on come last.
    pub(crate) fn new(late: usize) -> Self {
        Order {
            late,
            ..Order::default()
        }
    }

    /// Whether zan asks the late locations first now.
    pub(crate) fn late_first(&self) -> bool {
        self.late > 0
            && !self.early_hit.load(Ordering::Relaxed)
            && self.probed.load(Ordering::Relaxed) >= PROBE
    }

    /// The indexes of `len` locations, in the order to ask them.
    fn sequence(&self, len: usize) -> impl Iterator<Item = usize> {
        let late = self.late.min(len);
        let (first, second) = if self.late_first() {
            (late..len, 0..late)
        } else {
            (0..len, 0..0)
        };
        first.chain(second)
    }

    /// Note that a file came from the location `index`, or from none.
    fn note(&self, index: Option<usize>) {
        if index.is_some_and(|i| i < self.late) {
            self.early_hit.store(true, Ordering::Relaxed);
        }
        self.probed.fetch_add(1, Ordering::Relaxed);
    }
}

/// Downloads files from a list of locations into one directory.
#[derive(Debug)]
pub(crate) struct Downloader<'a> {
    pub(crate) client: &'a Client,
    pub(crate) locations: &'a [Location],
    pub(crate) dir: &'a Path,
    pub(crate) staging: Option<&'a Path>,
    pub(crate) order: Order,
}

impl Downloader<'_> {
    /// Download the file `name`. zan tries each location in the order of
    /// [`Order`]. A `404` sends zan to the next location. Any other error
    /// stops zan for this file.
    pub(crate) fn fetch(&self, name: &str) -> Result<Fetched, Error> {
        for index in self.order.sequence(self.locations.len()) {
            match self.fetch_from(&self.locations[index].file_url(name), name) {
                Ok(bytes) => {
                    self.order.note(Some(index));
                    return Ok(Fetched::Downloaded {
                        bytes,
                        location: index,
                    });
                }
                Err(Error::Http(e)) if matches!(e.kind(), ErrorKind::NotFound(_)) => {}
                Err(e) => return Err(e),
            }
        }
        self.order.note(None);
        Ok(Fetched::Missing)
    }

    /// Download `url` into the file `name`. If the download stops because
    /// it cannot continue, for example because the file changed on the
    /// server, zan downloads the file once more from the first byte.
    fn fetch_from(&self, url: &str, name: &str) -> Result<u64, Error> {
        let once = || {
            let body = self
                .client
                .get(url)
                .limit(MAX_FILE_SIZE)
                .send()
                .map_err(Error::Http)?;
            self.write(url, body, &self.dir.join(name))
        };
        match once() {
            Err(Error::Http(e)) if e.kind().needs_restart() => once(),
            result => result,
        }
    }

    /// Stream the body into a temporary file. Check the magic of the first
    /// bytes, then rename the file to `target`.
    fn write(&self, url: &str, mut body: impl Read, target: &Path) -> Result<u64, Error> {
        let mut options = AtomicOptions::new().sync(false).sync_dir(false);
        if let Some(staging) = self.staging {
            options = options.staging(staging);
        }
        let mut file = options.create(target).map_err(|e| Error::fs(&e))?;
        let temp = file.temp_path().to_path_buf();
        let mut buf = vec![0u8; 1 << 16];
        let mut head: Vec<u8> = Vec::with_capacity(8);
        let mut total: u64 = 0;
        loop {
            let n = match body.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(read_error(e, &temp)),
            };
            if head.len() < 8 {
                let take = (8 - head.len()).min(n);
                head.extend_from_slice(&buf[..take]);
                if head.len() >= 4 && !is_ltar(&head) {
                    return Err(not_ltar(url, &head));
                }
            }
            file.write_all(&buf[..n])
                .map_err(|e| Error::io("write", &temp, e))?;
            total += n as u64;
        }
        if head.len() < 4 {
            return Err(not_ltar(url, &head));
        }
        file.commit().map_err(|e| Error::fs(&e))?;
        Ok(total)
    }
}

fn read_error(error: io::Error, temp: &Path) -> Error {
    match zan_http::Error::from_io(error) {
        Ok(http) => Error::Http(http),
        Err(io) => Error::io("download into", temp, io),
    }
}

fn not_ltar(url: &str, head: &[u8]) -> Error {
    use std::fmt::Write as _;
    let mut start = String::new();
    for b in head {
        let _ = write!(start, "{b:02x}");
    }
    Error::NotLtar {
        url: url.to_owned(),
        start,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sequence(order: &Order, len: usize) -> Vec<usize> {
        order.sequence(len).collect()
    }

    #[test]
    fn the_late_locations_come_first_when_the_first_files_are_not_early() {
        let order = Order::new(2);
        assert_eq!(sequence(&order, 3), [0, 1, 2]);
        for _ in 0..PROBE - 1 {
            order.note(Some(2));
        }
        assert_eq!(sequence(&order, 3), [0, 1, 2]);
        // A file that no location had counts too.
        order.note(None);
        assert!(order.late_first());
        assert_eq!(sequence(&order, 3), [2, 0, 1]);
    }

    #[test]
    fn one_early_file_keeps_the_order() {
        let order = Order::new(1);
        order.note(Some(0));
        for _ in 0..PROBE * 2 {
            order.note(Some(1));
        }
        assert!(!order.late_first());
        assert_eq!(sequence(&order, 2), [0, 1]);
    }

    #[test]
    fn without_late_locations_the_order_stays() {
        for late in [0, 2] {
            let order = Order::new(late);
            for _ in 0..PROBE {
                order.note(None);
            }
            assert_eq!(sequence(&order, 2), [0, 1], "late {late}");
        }
    }
}
