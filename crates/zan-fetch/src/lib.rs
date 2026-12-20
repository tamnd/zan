//! Streaming archive verification and strict tar extraction for zan.
//!
//! [`unpack`] reads a `.tar.zst` download in one pass. It computes the
//! SHA-256 of the raw bytes, checks the zstd magic, decodes the stream with
//! a bounded window, reads the tar entries with zan's own strict reader,
//! checks each entry against the path rules and writes it into a new
//! directory. At the end it compares the size and the SHA-256 with the
//! expected values. On any error the directory is deleted.
//!
//! The archive is never stored on disk as a whole. Nothing is written
//! outside the destination directory.

mod error;
mod extract;
pub mod rules;
pub mod tar;
mod verify;

pub use error::{Error, LimitKind};
pub use extract::{ExtractOptions, Limits, MIN_MTIME, Summary, extract};
pub use rules::{Reason, Unsafe};
pub use verify::{
    HashingReader, ParseSha256Error, SNIFF_SIZE, Sha256, WINDOW_LOG_MAX, ZSTD_MAGIC, sniff,
};

use std::fs;
use std::io::{self, BufReader, Read};
use std::path::Path;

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
    let input = io::Cursor::new(prefix).chain(raw);
    let mut decoder = zstd::stream::read::Decoder::new(input).map_err(Error::Read)?;
    decoder
        .window_log_max(WINDOW_LOG_MAX)
        .map_err(Error::Read)?;
    extract::extract_into(BufReader::with_capacity(256 * 1024, decoder), dest, options)
}

fn remove(dest: &Path) {
    // The error is not useful to the caller, who has a better one.
    let _ = fs::remove_dir_all(dest);
}
