//! Read the header and the imports of Lean `.olean` files.
//!
//! An `.olean` file is an image of Lean objects, made to be mapped into
//! memory at a fixed address. This crate reads only two parts of it:
//!
//! - [`read_header`] reads the fixed header: the olean version, the flags,
//!   the Lean version, the Git commit of Lean and the base address.
//! - [`read`] also reads the imports of the module and whether the module
//!   starts with `module`. Lean gives the same data for the source file
//!   with `lean --deps-json`.
//!
//! The crate knows olean versions 2 (Lean 4.36), 4 (Lean 4.37) and 5
//! (Lean 4.38). It never changes an `.olean` file, and it does no I/O: the
//! caller gives the bytes.
//!
//! The layout comes from `src/library/module.cpp`, `src/include/lean/lean.h`
//! and `src/Lean/Environment.lean` in Lean 4 (Apache-2.0).
//!
//! ```
//! let error = zan_olean::read_header(b"not an olean").unwrap_err();
//! assert_eq!(error, zan_olean::Error::NotOlean);
//! ```

#![cfg_attr(not(test), warn(clippy::disallowed_methods))]

mod error;
mod object;

pub use error::Error;
pub use zan_imports::{Import, Name, Part};

/// The first five bytes of each `.olean` file.
pub const MAGIC: &[u8; 5] = b"olean";

/// The length of the fixed header in bytes.
pub const HEADER_LEN: usize = 88;

/// The olean versions that this crate reads.
pub const VERSIONS: [u8; 3] = [2, 4, 5];

/// The fixed header of an `.olean` file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Header {
    /// The olean version: 2, 4 or 5.
    pub version: u8,
    /// The flags. In version 2, bit 0 tells that Lean used GMP for big
    /// numbers. Version 5 always has 0.
    pub flags: u8,
    /// The Lean version that made the file, such as `4.36.0`.
    pub lean_version: String,
    /// The Git commit of the Lean that made the file. An official Lean
    /// reads only files from its own commit.
    pub githash: String,
    /// The address at which Lean maps the file into memory.
    pub base_addr: u64,
}

/// The data of an `.olean` file that zan uses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Olean {
    /// The fixed header.
    pub header: Header,
    /// The imports of the module, in the order of the source file. They
    /// include the implicit imports of `Init`.
    pub imports: Vec<Import>,
    /// The module starts with `module`.
    pub is_module: bool,
}

/// Read the fixed header of an `.olean` file.
///
/// `bytes` must contain at least the first [`HEADER_LEN`] bytes of the
/// file. The function refuses olean versions that are not in
/// [`VERSIONS`].
pub fn read_header(bytes: &[u8]) -> Result<Header, Error> {
    let Some(header) = bytes.get(..HEADER_LEN) else {
        return Err(Error::NotOlean);
    };
    if &header[..5] != MAGIC {
        return Err(Error::NotOlean);
    }
    let version = header[5];
    let lean_version = text(&header[7..40]);
    if !VERSIONS.contains(&version) {
        return Err(Error::UnknownVersion {
            version,
            lean_version,
        });
    }
    let mut base = [0; 8];
    base.copy_from_slice(&header[80..88]);
    Ok(Header {
        version,
        flags: header[6],
        lean_version,
        githash: text(&header[40..80]),
        base_addr: u64::from_le_bytes(base),
    })
}

/// Read the header, the imports and the module flag of an `.olean` file.
///
/// `bytes` must be the full file. The function checks each object that it
/// reads, so a damaged file gives an error and never a panic.
pub fn read(bytes: &[u8]) -> Result<Olean, Error> {
    let header = read_header(bytes)?;
    let image = object::Image::new(bytes, &header)?;
    let (imports, is_module) = image.module()?;
    Ok(Olean {
        header,
        imports,
        is_module,
    })
}

/// A text field of the header: the bytes up to the first NUL.
fn text(field: &[u8]) -> String {
    let end = field.iter().position(|&b| b == 0).unwrap_or(field.len());
    String::from_utf8_lossy(&field[..end]).into_owned()
}

#[cfg(test)]
mod tests;
