//! Download one cache file into the cache directory.

use std::io::{self, Read, Write};
use std::path::Path;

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

/// Downloads files from a list of locations into one directory.
#[derive(Debug)]
pub(crate) struct Downloader<'a> {
    pub(crate) client: &'a Client,
    pub(crate) locations: &'a [Location],
    pub(crate) dir: &'a Path,
    pub(crate) staging: Option<&'a Path>,
}

impl Downloader<'_> {
    /// Download the file `name`. zan tries each location in order. A `404`
    /// sends zan to the next location.
    pub(crate) fn fetch(&self, name: &str) -> Result<Fetched, Error> {
        for (index, location) in self.locations.iter().enumerate() {
            match self.fetch_from(&location.file_url(name), name) {
                Ok(bytes) => {
                    return Ok(Fetched::Downloaded {
                        bytes,
                        location: index,
                    });
                }
                Err(Error::Http(e)) if matches!(e.kind(), ErrorKind::NotFound(_)) => {}
                Err(e) => return Err(e),
            }
        }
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
