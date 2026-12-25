//! Write a bundle.

use std::io::{self, ErrorKind, Read, Seek, SeekFrom, Write};

use crate::error::Error;
use crate::index::Index;
use crate::tar::{BLOCK, END, header, padding};

/// The size of the buffer for the data of a part.
pub(crate) const BUFFER: usize = 128 * 1024;

/// The zeros after the data of an entry.
const ZEROS: [u8; END] = [0; END];

/// Writes a bundle: first the index, then each part in the order of
/// [`Index::parts`].
///
/// The index stands before the parts, but it has their hashes. So the
/// writer first writes it with zeros for the hashes, and
/// [`Writer::finish`] writes it again.
#[derive(Debug)]
pub struct Writer<W> {
    out: W,
    index: Index,
    start: u64,
    next: usize,
    buffer: Vec<u8>,
}

impl<W: Write + Seek> Writer<W> {
    /// Starts a bundle at the position of `out`. The hashes in `index` have
    /// no effect.
    pub fn new(mut out: W, index: Index) -> Result<Self, Error> {
        let start = write_index(&mut out, &index).map_err(Error::write(crate::INDEX))?;
        Ok(Self {
            out,
            index,
            start,
            next: 0,
            buffer: vec![0; BUFFER],
        })
    }

    /// The index with the hashes of the parts so far.
    pub fn index(&self) -> &Index {
        &self.index
    }

    /// The position in [`Index::parts`] of the part that [`Writer::add`]
    /// writes next, or `None` if the bundle has all parts.
    pub fn next(&self) -> Option<usize> {
        (self.next < self.index.parts().len()).then_some(self.next)
    }

    /// Writes the next part. `data` must have as many bytes as the index
    /// says. After an error the bundle is not complete, and the caller has
    /// to remove it.
    ///
    /// # Panics
    ///
    /// The bundle has all parts.
    pub fn add(&mut self, mut data: impl Read) -> Result<(), Error> {
        let i = self.next;
        let part = &self.index.parts()[i];
        let path = part.path.as_str();
        let changed = || Error::SizeChanged {
            path: path.to_owned(),
            expected: part.size,
        };
        self.out
            .write_all(&header(path, part.size, self.index.kind(i).mode()))
            .map_err(Error::write(path))?;
        let mut hasher = blake3::Hasher::new();
        let mut left = part.size;
        loop {
            // One byte more than the part has, to see data that is too long.
            let want = usize::try_from(left.saturating_add(1)).map_or(BUFFER, |n| n.min(BUFFER));
            let n = match data.read(&mut self.buffer[..want]) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => return Err(Error::read(path)(e)),
            };
            left = left.checked_sub(n as u64).ok_or_else(changed)?;
            hasher.update(&self.buffer[..n]);
            self.out
                .write_all(&self.buffer[..n])
                .map_err(Error::write(path))?;
        }
        if left > 0 {
            return Err(changed());
        }
        pad(&mut self.out, part.size).map_err(Error::write(path))?;
        self.index.set_hash(i, hasher.finalize());
        self.next += 1;
        Ok(())
    }

    /// Writes the end of the bundle and the index with all hashes. Gives
    /// the output, whose position is the end of the bundle, and the index.
    ///
    /// # Panics
    ///
    /// The bundle does not have all parts.
    pub fn finish(mut self) -> Result<(W, Index), Error> {
        assert!(self.next().is_none(), "the bundle has all parts");
        let out = &mut self.out;
        let mut end = || {
            out.write_all(&ZEROS)?;
            let end = out.stream_position()?;
            out.seek(SeekFrom::Start(self.start))?;
            write_index(out, &self.index)?;
            out.seek(SeekFrom::Start(end))?;
            out.flush()
        };
        end().map_err(Error::write(crate::INDEX))?;
        Ok((self.out, self.index))
    }
}

/// Writes the entry of the index and gives its position.
fn write_index<W: Write + Seek>(out: &mut W, index: &Index) -> io::Result<u64> {
    let start = out.stream_position()?;
    let text = index.encode();
    out.write_all(&header(crate::INDEX, text.len() as u64, 0o644))?;
    out.write_all(text.as_bytes())?;
    pad(out, text.len() as u64)?;
    Ok(start)
}

/// Writes zeros up to the end of the block.
fn pad(out: &mut impl Write, size: u64) -> io::Result<()> {
    let n = usize::try_from(padding(size)).unwrap_or(BLOCK);
    out.write_all(&ZEROS[..n])
}
