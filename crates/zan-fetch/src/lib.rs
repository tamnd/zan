//! Streaming archive verification and strict tar extraction for zan.
//!
//! [`unpack`] reads a `.tar.zst` download in one pass. It computes the
//! SHA-256 of the raw bytes, checks the zstd magic, decodes the stream with
//! a bounded window, reads the tar entries with zan's own strict reader,
//! checks each entry against the path rules and writes it into a new
//! directory. At the end it compares the size and the SHA-256 with the
//! expected values. On any error the directory is deleted.
//!
//! The stages run at the same time: one thread reads and hashes the raw
//! bytes, one decodes them and reads the tar entries, and a few write the
//! files. The buffers between them have a fixed limit.
//!
//! The archive is never stored on disk as a whole. Nothing is written
//! outside the destination directory.
//!
//! [`download`] does the same for a URL. It reads the body of the response
//! through `zan-http`, which retries and resumes, and it downloads the
//! archive one more time if the first copy fails verification.
//! [`download_file`] writes the archive to a file, as it is.

#![cfg_attr(not(test), warn(clippy::disallowed_methods))]

mod ahead;
mod error;
mod extract;
mod file;
pub mod rules;
pub mod tar;
mod verify;
mod write;

pub use error::{Error, LimitKind};
pub use extract::{ExtractOptions, Limits, MIN_MTIME, Summary, extract};
pub use file::download_file;
pub use rules::{Reason, Unsafe};
pub use verify::{
    HashingReader, HashingWriter, ParseSha256Error, SNIFF_SIZE, Sha256, WINDOW_LOG_MAX, ZSTD_MAGIC,
    sniff,
};

use std::io::{self, BufReader, Read};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

/// The values that a download must match.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Expected {
    /// The SHA-256 of the compressed archive.
    pub sha256: Option<Sha256>,
    /// The size of the compressed archive in bytes.
    pub size: Option<u64>,
}

/// The result of [`unpack`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unpacked {
    /// What the extraction wrote.
    pub summary: Summary,
    /// The SHA-256 of the compressed archive.
    pub sha256: Sha256,
    /// The size of the compressed archive in bytes.
    pub size: u64,
}

/// Download a `.tar.zst` archive, verify it and extract it into `dest`.
///
/// The expected size is also the limit for the body of the response. If
/// the archive fails verification, for example because a byte changed on
/// the way, zan downloads it one more time. A second failure is an error.
/// zan also downloads it again if the body cannot continue, for example
/// because the file changed on the server. Other HTTP errors are not
/// retried here, because the client retried them.
pub fn download(
    client: &zan_http::Client,
    url: &str,
    dest: &Path,
    expected: &Expected,
    options: &ExtractOptions,
) -> Result<Unpacked, Error> {
    download_with_progress(client, url, dest, expected, options, &mut |_| {})
}

/// The same as [`download`], and it calls `progress` while the body is read.
///
/// If zan downloads the archive a second time, the counts start again at 0.
pub fn download_with_progress(
    client: &zan_http::Client,
    url: &str,
    dest: &Path,
    expected: &Expected,
    options: &ExtractOptions,
    progress: &mut dyn FnMut(zan_http::Progress),
) -> Result<Unpacked, Error> {
    download_until(
        client,
        url,
        dest,
        expected,
        options,
        &AtomicBool::new(false),
        progress,
    )
}

/// The same as [`download_with_progress`], but the download stops when
/// `stop` becomes true. Then the result is an error, and `dest` is
/// deleted. zan looks at `stop` before each read of the body, so a read
/// that already waits for the server ends first.
pub fn download_until(
    client: &zan_http::Client,
    url: &str,
    dest: &Path,
    expected: &Expected,
    options: &ExtractOptions,
    stop: &AtomicBool,
    progress: &mut dyn FnMut(zan_http::Progress),
) -> Result<Unpacked, Error> {
    let mut once = || {
        let body = client
            .get(url)
            .limit(expected.size)
            .send()
            .map_err(Error::Http)?
            .on_progress(&mut *progress);
        let body = Until { input: body, stop };
        unpack(body, dest, expected, options).map_err(Error::lift)
    };
    match once() {
        Err(e) if e.download_again_helps() && !stop.load(Ordering::Acquire) => once(),
        result => result,
    }
}

/// A reader that fails when `stop` is true.
struct Until<'s, R> {
    input: R,
    stop: &'s AtomicBool,
}

impl<R: Read> Read for Until<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.stop.load(Ordering::Acquire) {
            return Err(io::Error::other("the download was stopped"));
        }
        self.input.read(buf)
    }
}

/// Verify and extract a `.tar.zst` stream into `dest`.
///
/// `dest` must not exist, or it must be an empty directory. On an error,
/// `dest` is deleted.
pub fn unpack<R: Read>(
    input: R,
    dest: &Path,
    expected: &Expected,
    options: &ExtractOptions,
) -> Result<Unpacked, Error> {
    let mut raw = HashingReader::new(input, expected.size);
    let too_large = |e: Error, raw: &HashingReader<R>| match expected.size {
        Some(limit) if raw.exceeded() => Error::TooLarge { limit },
        _ => e,
    };
    let prefix = sniff(&mut raw).map_err(|e| too_large(e, &raw))?;
    extract::prepare(dest)?;
    let result = decode(prefix, &mut raw, dest, options)
        .and_then(|summary| {
            io::copy(&mut raw, &mut io::sink()).map_err(Error::Read)?;
            Ok(summary)
        })
        .map_err(|e| too_large(e, &raw));
    let summary = match result {
        Ok(summary) => summary,
        Err(e) => {
            remove(dest);
            return Err(e);
        }
    };
    let (sha256, size) = raw.finish();
    if let Some(expected) = expected.size
        && expected != size
    {
        remove(dest);
        return Err(Error::SizeMismatch {
            expected,
            actual: size,
        });
    }
    if let Some(expected) = expected.sha256
        && expected != sha256
    {
        remove(dest);
        return Err(Error::Sha256Mismatch {
            expected,
            actual: sha256,
        });
    }
    Ok(Unpacked {
        summary,
        sha256,
        size,
    })
}

fn decode<R: Read>(
    prefix: Vec<u8>,
    raw: &mut HashingReader<R>,
    dest: &Path,
    options: &ExtractOptions,
) -> Result<Summary, Error> {
    ahead::read_ahead(raw, |ahead| {
        let input = io::Cursor::new(prefix).chain(ahead);
        let mut decoder = zstd::stream::read::Decoder::new(input).map_err(Error::Read)?;
        decoder
            .window_log_max(WINDOW_LOG_MAX)
            .map_err(Error::Read)?;
        // A read of a whole buffer of a file goes past this one.
        let input = BufReader::with_capacity(64 * 1024, decoder);
        extract::extract_into(input, dest, options)
    })
}

fn remove(dest: &Path) {
    // The error is not useful to the caller, who has a better one.
    zan_fs::clean_dir(dest);
}
