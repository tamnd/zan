//! Download an archive to a file, as it is.

use std::fs::File;
use std::io::{ErrorKind, Read, Write as _};
use std::path::Path;

use crate::Expected;
use crate::error::Error;
use crate::verify::{HashingReader, sniff};

/// The size of the buffer between the network and the file.
const BUFFER: usize = 128 * 1024;

/// Downloads a `.tar.zst` archive to the file `dest` and checks its size
/// and its SHA-256. zan does not unpack it.
///
/// This stops at the first byte after the expected size. As with
/// [`download`](crate::download), zan downloads an archive that fails the
/// check one more time. On an error, `dest` is deleted. A `dest` that
/// exists is replaced.
pub fn download_file(
    client: &zan_http::Client,
    url: &str,
    dest: &Path,
    expected: &Expected,
    progress: &mut dyn FnMut(zan_http::Progress),
) -> Result<(), Error> {
    let mut once = || {
        let body = client
            .get(url)
            .limit(expected.size)
            .send()
            .map_err(Error::Http)?
            .on_progress(&mut *progress);
        copy(body, dest, expected).map_err(Error::lift)
    };
    let result = match once() {
        Err(e) if e.download_again_helps() => once(),
        result => result,
    };
    if result.is_err() {
        zan_fs::clean_file(dest);
    }
    result
}

/// Writes `input` to the new file `dest`, and checks what it wrote.
fn copy(input: impl Read, dest: &Path, expected: &Expected) -> Result<(), Error> {
    let mut raw = HashingReader::new(input, expected.size);
    write(&mut raw, dest).map_err(|e| match expected.size {
        Some(limit) if raw.exceeded() => Error::TooLarge { limit },
        _ => e,
    })?;
    let (sha256, size) = raw.finish();
    if let Some(expected) = expected.size
        && expected != size
    {
        return Err(Error::SizeMismatch {
            expected,
            actual: size,
        });
    }
    if let Some(expected) = expected.sha256
        && expected != sha256
    {
        return Err(Error::Sha256Mismatch {
            expected,
            actual: sha256,
        });
    }
    Ok(())
}

fn write(raw: &mut impl Read, dest: &Path) -> Result<(), Error> {
    let io = |op: &'static str| {
        move |source| Error::Io {
            op,
            path: dest.to_owned(),
            source,
        }
    };
    let start = sniff(raw)?;
    let mut file = File::create(dest).map_err(io("create file"))?;
    file.write_all(&start).map_err(io("write"))?;
    let mut buffer = vec![0; BUFFER];
    loop {
        let n = match raw.read(&mut buffer) {
            Ok(0) => return Ok(()),
            Ok(n) => n,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(Error::Read(e)),
        };
        file.write_all(&buffer[..n]).map_err(io("write"))?;
    }
}
