//! Read a bundle that another person made.

use std::io::{ErrorKind, Read, Write};

use crate::error::Error;
use crate::index::{Id, Index, MAX_INDEX};
use crate::tar::{BLOCK, END, header, padding, size_field};
use crate::writer::BUFFER;

/// Reads a bundle from its start to its end and checks each byte.
///
/// [`Reader::open`] reads the index. Then the caller calls
/// [`Reader::copy_to`] or [`Reader::skip`] for each part of
/// [`Index::parts`], and [`Reader::finish`] at the end.
///
/// The reader takes no memory for a size that the file only claims: the
/// index can have [`MAX_INDEX`] bytes, and a part goes through a buffer.
#[derive(Debug)]
pub struct Reader<R> {
    input: R,
    index: Index,
    id: Id,
    next: usize,
    offset: u64,
    buffer: Vec<u8>,
}

impl<R: Read> Reader<R> {
    /// Reads the index and checks the rules of the format.
    pub fn open(mut input: R) -> Result<Self, Error> {
        let mut block = [0u8; BLOCK];
        let n = fill(&mut input, &mut block).map_err(Error::read(crate::INDEX))?;
        let size = size_field(&block).filter(|_| n == BLOCK);
        let size = size.ok_or(Error::NotABundle)?;
        if block != header(crate::INDEX, size, 0o644) {
            return Err(Error::NotABundle);
        }
        if size > MAX_INDEX as u64 {
            return Err(Error::BadIndex(format!(
                "it has more than {MAX_INDEX} bytes"
            )));
        }
        // The buffer grows with the bytes that come, not with `size`.
        let mut text = Vec::new();
        let read = (&mut input)
            .take(size)
            .read_to_end(&mut text)
            .map_err(Error::read(crate::INDEX))?;
        let mut offset = (BLOCK + read) as u64;
        if (read as u64) < size {
            return Err(Error::Truncated { offset });
        }
        read_padding(&mut input, crate::INDEX, size, &mut offset)?;
        let index = Index::parse(&text)?;
        Ok(Self {
            input,
            id: index.id(),
            index,
            next: 0,
            offset,
            buffer: vec![0; BUFFER],
        })
    }

    /// The index. Its form is checked, but the parts can still differ from
    /// it.
    pub fn index(&self) -> &Index {
        &self.index
    }

    /// The bundle id.
    pub fn id(&self) -> Id {
        self.id
    }

    /// The position in [`Index::parts`] of the next part, or `None` after
    /// the last one.
    pub fn next(&self) -> Option<usize> {
        (self.next < self.index.parts().len()).then_some(self.next)
    }

    /// Copies the next part to `out`. The bytes in `out` are good only if
    /// this gives `Ok`: zan knows the hash after the last byte. So `out` is
    /// a file with a temporary name.
    ///
    /// # Panics
    ///
    /// The bundle has no more part.
    pub fn copy_to(&mut self, out: &mut impl Write) -> Result<(), Error> {
        let i = self.next;
        let part = &self.index.parts()[i];
        let path = part.path.as_str();
        let mut block = [0u8; BLOCK];
        let n = fill(&mut self.input, &mut block).map_err(Error::read(path))?;
        if n < BLOCK {
            return Err(Error::Truncated {
                offset: self.offset + n as u64,
            });
        }
        if block != header(path, part.size, self.index.kind(i).mode()) {
            return Err(Error::BadEntry {
                path: path.to_owned(),
                offset: self.offset,
            });
        }
        self.offset += BLOCK as u64;
        let mut hasher = blake3::Hasher::new();
        let mut left = part.size;
        while left > 0 {
            let want = usize::try_from(left).map_or(BUFFER, |n| n.min(BUFFER));
            let buffer = &mut self.buffer[..want];
            let n = fill(&mut self.input, buffer).map_err(Error::read(path))?;
            self.offset += n as u64;
            if n < want {
                return Err(Error::Truncated {
                    offset: self.offset,
                });
            }
            hasher.update(buffer);
            out.write_all(buffer).map_err(Error::write(path))?;
            left -= n as u64;
        }
        if hasher.finalize() != part.blake3 {
            return Err(Error::BadPart {
                path: path.to_owned(),
            });
        }
        read_padding(&mut self.input, path, part.size, &mut self.offset)?;
        self.next += 1;
        Ok(())
    }

    /// Reads and checks the next part, and keeps nothing of it.
    ///
    /// # Panics
    ///
    /// The bundle has no more part.
    pub fn skip(&mut self) -> Result<(), Error> {
        self.copy_to(&mut std::io::sink())
    }

    /// Checks that the bundle ends after the last part. Parts that the
    /// caller did not read are checked here.
    pub fn finish(mut self) -> Result<(), Error> {
        while self.next().is_some() {
            self.skip()?;
        }
        // One byte more than the end marker, to see data after it.
        let mut end = [0u8; END + 1];
        let n = fill(&mut self.input, &mut end).map_err(Error::read(crate::INDEX))?;
        if let Some(at) = end.iter().position(|&b| b != 0) {
            return Err(Error::TrailingData {
                offset: self.offset + at as u64,
            });
        }
        if n > END {
            return Err(Error::TrailingData {
                offset: self.offset + END as u64,
            });
        }
        if n < END {
            return Err(Error::Truncated {
                offset: self.offset + n as u64,
            });
        }
        Ok(())
    }
}

/// Reads until `buffer` is full or the input ends. Gives the number of
/// bytes.
fn fill(input: &mut impl Read, buffer: &mut [u8]) -> std::io::Result<usize> {
    let mut filled = 0;
    while filled < buffer.len() {
        match input.read(&mut buffer[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(filled)
}

/// Reads the zeros after the data of an entry.
fn read_padding(
    input: &mut impl Read,
    path: &str,
    size: u64,
    offset: &mut u64,
) -> Result<(), Error> {
    let mut zeros = [0u8; BLOCK];
    let want = usize::try_from(padding(size)).unwrap_or(BLOCK);
    let n = fill(input, &mut zeros[..want]).map_err(Error::read(path))?;
    *offset += n as u64;
    if n < want {
        return Err(Error::Truncated { offset: *offset });
    }
    if zeros.iter().any(|&b| b != 0) {
        return Err(Error::BadPart {
            path: path.to_owned(),
        });
    }
    Ok(())
}
