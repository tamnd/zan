//! A reader for the compacted Lean objects in an `.olean` file.
//!
//! Each object starts with an 8-byte header (`lean_object` in
//! `src/include/lean/lean.h`): a 32-bit reference count, a 16-bit size, the
//! number of pointer fields and a tag. A pointer is the address of an object
//! when Lean maps the file at the base address of the header. A pointer
//! with bit 0 set is not an object but a small number `n`, stored as
//! `2 * n + 1`.

use zan_imports::{Import, Name, Part};

use crate::{Error, HEADER_LEN, Header};

/// The tag of an array object.
const TAG_ARRAY: u8 = 246;
/// The tag of a string object.
const TAG_STRING: u8 = 249;
/// The tag of `Name.str`.
const TAG_NAME_STR: u8 = 1;
/// The tag of `Name.num`.
const TAG_NAME_NUM: u8 = 2;
/// The pointer of `Name.anonymous`: the small number 0.
const ANONYMOUS: u64 = 1;
/// The smallest size of a `Name.str` or `Name.num` object: the header,
/// two pointers and the cached hash.
const NAME_SIZE: usize = 32;

/// The compacted data of an `.olean` file.
#[derive(Debug)]
pub(crate) struct Image<'a> {
    /// The full file.
    bytes: &'a [u8],
    /// The address of byte 0 of the file.
    base: u64,
    /// The offset of the first byte of the data.
    start: usize,
    /// The offset after the last byte of the data.
    end: usize,
}

/// An object header.
#[derive(Debug, Clone, Copy)]
struct Object {
    /// The offset of the object in the file.
    offset: usize,
    /// The number of pointer fields of a constructor.
    fields: u8,
    /// The constructor index or the kind of the object.
    tag: u8,
}

impl<'a> Image<'a> {
    /// Find the compacted data after the header.
    ///
    /// In version 2 the data continues to the end of the file. Versions 4
    /// and 5 store the size of the data first, and tables for closures
    /// follow the data.
    pub(crate) fn new(bytes: &'a [u8], header: &Header) -> Result<Self, Error> {
        let (start, end) = if header.version == 2 {
            (HEADER_LEN, bytes.len())
        } else {
            let size = word(bytes, HEADER_LEN, bytes.len())?;
            let start = HEADER_LEN + 8;
            let end = usize::try_from(size)
                .ok()
                .and_then(|size| start.checked_add(size))
                .filter(|&end| end <= bytes.len())
                .ok_or_else(|| {
                    malformed(
                        HEADER_LEN,
                        format!("the data size {size} is larger than the file"),
                    )
                })?;
            (start, end)
        };
        Ok(Image {
            bytes,
            base: header.base_addr,
            start,
            end,
        })
    }

    /// Read the imports and the module flag of the root object.
    ///
    /// The first word of the data points to the root object, which is a
    /// `ModuleData`. Its first pointer field is the import array. Its only
    /// scalar field is `isModule`, after the pointer fields. Lean 4.38 added
    /// two pointer fields, so the reader uses the field count of the object.
    pub(crate) fn module(&self) -> Result<(Vec<Import>, bool), Error> {
        let root = self.object(self.word(self.start)?, self.start)?;
        if root.tag != 0 || root.fields == 0 {
            return Err(malformed(root.offset, "the root object is not module data"));
        }
        let is_module = self.bool(root.offset + 8 + 8 * usize::from(root.fields))?;
        let mut imports = Vec::new();
        for (field, pointer) in self.array(root.offset + 8)? {
            imports.push(self.import(pointer, field)?);
        }
        Ok((imports, is_module))
    }

    /// Read an `Import`: one pointer field for the name, then the bytes
    /// `importAll`, `isExported` and `isMeta`.
    fn import(&self, pointer: u64, field: usize) -> Result<Import, Error> {
        let object = self.object(pointer, field)?;
        if object.tag != 0 || object.fields != 1 {
            return Err(malformed(
                object.offset,
                "an import is not an `Import` object",
            ));
        }
        Ok(Import {
            module: self.name(object.offset + 8)?,
            import_all: self.bool(object.offset + 16)?,
            is_exported: self.bool(object.offset + 17)?,
            is_meta: self.bool(object.offset + 18)?,
        })
    }

    /// Read the name that the pointer at `field` points to.
    fn name(&self, field: usize) -> Result<Name, Error> {
        let mut parts = Vec::new();
        let mut field = field;
        let mut pointer = self.word(field)?;
        // Each part is a separate object, so a longer chain has a cycle.
        let limit = (self.end - self.start) / NAME_SIZE;
        while pointer != ANONYMOUS {
            if parts.len() > limit {
                return Err(malformed(field, "a name has a cycle"));
            }
            let object = self.object(pointer, field)?;
            if object.fields != 2 || !matches!(object.tag, TAG_NAME_STR | TAG_NAME_NUM) {
                return Err(malformed(
                    object.offset,
                    "a module name is not a `Name` object",
                ));
            }
            let value = object.offset + 16;
            parts.push(if object.tag == TAG_NAME_STR {
                Part::Str(self.string(value)?)
            } else {
                let number = self.word(value)?;
                if number & 1 == 0 {
                    return Err(malformed(value, "a number in a name is too large"));
                }
                Part::Num((number >> 1).to_string())
            });
            field = object.offset + 8;
            pointer = self.word(field)?;
        }
        parts.reverse();
        Ok(Name::from_parts(parts))
    }

    /// Read the string that the pointer at `field` points to.
    ///
    /// A string object stores its size in bytes with the final NUL at +8,
    /// and the UTF-8 bytes at +32.
    fn string(&self, field: usize) -> Result<String, Error> {
        let object = self.object(self.word(field)?, field)?;
        if object.tag != TAG_STRING {
            return Err(malformed(object.offset, "a name part is not a string"));
        }
        let size = self.word(object.offset + 8)?;
        let data = object.offset + 32;
        let bytes = usize::try_from(size)
            .ok()
            .filter(|&size| size > 0 && size <= self.end.saturating_sub(data))
            .map(|size| &self.bytes[data..data + size])
            .ok_or_else(|| {
                malformed(
                    object.offset,
                    format!("the string size {size} is not valid"),
                )
            })?;
        let (last, text) = bytes.split_last().unwrap_or((&0, bytes));
        if *last != 0 {
            return Err(malformed(object.offset, "a string does not end with NUL"));
        }
        String::from_utf8(text.to_vec()).map_err(|error| {
            malformed(
                data + error.utf8_error().valid_up_to(),
                "a string is not UTF-8",
            )
        })
    }

    /// Read the array that the pointer at `field` points to. Give the offset
    /// and the value of each element.
    ///
    /// An array object stores its size at +8 and the elements at +24.
    fn array(&self, field: usize) -> Result<Vec<(usize, u64)>, Error> {
        let object = self.object(self.word(field)?, field)?;
        if object.tag != TAG_ARRAY {
            return Err(malformed(object.offset, "the imports are not an array"));
        }
        let size = self.word(object.offset + 8)?;
        let data = object.offset + 24;
        let count = usize::try_from(size)
            .ok()
            .filter(|&size| size <= self.end.saturating_sub(data) / 8)
            .ok_or_else(|| {
                malformed(object.offset, format!("the array size {size} is not valid"))
            })?;
        (0..count)
            .map(|index| {
                let element = data + 8 * index;
                Ok((element, self.word(element)?))
            })
            .collect()
    }

    /// Find the object that `pointer` points to. `field` is the offset of
    /// the pointer, for the error.
    fn object(&self, pointer: u64, field: usize) -> Result<Object, Error> {
        let offset = pointer
            .checked_sub(self.base)
            .filter(|_| pointer.is_multiple_of(8))
            .and_then(|offset| usize::try_from(offset).ok())
            .filter(|&offset| offset >= self.start && offset <= self.end.saturating_sub(8))
            .ok_or_else(|| {
                malformed(
                    field,
                    format!("the pointer {pointer:#x} is not in the data of the file"),
                )
            })?;
        Ok(Object {
            offset,
            fields: self.bytes[offset + 6],
            tag: self.bytes[offset + 7],
        })
    }

    /// Read the little-endian word at `offset`.
    fn word(&self, offset: usize) -> Result<u64, Error> {
        word(self.bytes, offset, self.end)
    }

    /// Read the boolean byte at `offset`.
    fn bool(&self, offset: usize) -> Result<bool, Error> {
        match self.bytes[..self.end].get(offset) {
            Some(0) => Ok(false),
            Some(1) => Ok(true),
            Some(value) => Err(malformed(
                offset,
                format!("the boolean {value} is not 0 or 1"),
            )),
            None => Err(malformed(offset, "the data ends before an object ends")),
        }
    }
}

/// Read the little-endian word at `offset` of `bytes[..end]`.
fn word(bytes: &[u8], offset: usize, end: usize) -> Result<u64, Error> {
    bytes[..end]
        .get(offset..)
        .and_then(|rest| rest.first_chunk::<8>())
        .map(|word| u64::from_le_bytes(*word))
        .ok_or_else(|| malformed(offset, "the data ends before an object ends"))
}

/// A malformed-data error at `offset`.
fn malformed(offset: usize, message: impl Into<String>) -> Error {
    Error::Malformed {
        offset: u64::try_from(offset).unwrap_or(u64::MAX),
        message: message.into(),
    }
}
