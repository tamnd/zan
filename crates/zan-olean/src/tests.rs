//! Tests with `.olean` files that the tests make.

use super::*;

/// The base address of the test files.
const BASE: u64 = 0x1000_0000;

/// A writer for small `.olean` files.
struct Builder {
    /// The olean version.
    version: u8,
    /// The compacted data. The first word is the root pointer.
    data: Vec<u8>,
}

impl Builder {
    fn new(version: u8) -> Self {
        Builder {
            version,
            data: vec![0; 8],
        }
    }

    /// The offset of the data in the file.
    fn start(&self) -> u64 {
        if self.version == 2 { 88 } else { 96 }
    }

    /// Add an object and give its address.
    fn object(&mut self, fields: u8, tag: u8, body: &[u8]) -> u64 {
        let address = BASE + self.start() + self.data.len() as u64;
        self.data
            .extend_from_slice(&[0, 0, 0, 0, 0, 0, fields, tag]);
        self.data.extend_from_slice(body);
        while !self.data.len().is_multiple_of(8) {
            self.data.push(0);
        }
        address
    }

    fn string(&mut self, text: &str) -> u64 {
        let size = text.len() as u64 + 1;
        let mut body = Vec::new();
        body.extend_from_slice(&size.to_le_bytes());
        body.extend_from_slice(&size.to_le_bytes());
        body.extend_from_slice(&(text.chars().count() as u64).to_le_bytes());
        body.extend_from_slice(text.as_bytes());
        body.push(0);
        self.object(0, 249, &body)
    }

    fn name(&mut self, parts: &[Part]) -> u64 {
        let mut pointer = 1;
        for part in parts {
            let (tag, value) = match part {
                Part::Str(text) => (1, self.string(text)),
                Part::Num(digits) => (2, digits.parse::<u64>().unwrap() * 2 + 1),
            };
            pointer = self.object(2, tag, &words(&[pointer, value, 0x1234]));
        }
        pointer
    }

    fn import(&mut self, import: &Import) -> u64 {
        let name = self.name(import.module.parts());
        let mut body = words(&[name]);
        body.extend_from_slice(&[
            u8::from(import.import_all),
            u8::from(import.is_exported),
            u8::from(import.is_meta),
        ]);
        self.object(1, 0, &body)
    }

    fn array(&mut self, elements: &[u64]) -> u64 {
        let size = elements.len() as u64;
        let mut body = words(&[size, size]);
        body.extend_from_slice(&words(elements));
        self.object(0, 246, &body)
    }

    /// Add the module data, set the root pointer, and give the file.
    fn module(mut self, imports: &[Import], is_module: bool) -> Vec<u8> {
        let imports: Vec<u64> = imports.iter().map(|import| self.import(import)).collect();
        let fields = if self.version == 5 { 7 } else { 5 };
        let mut pointers = vec![self.array(&imports)];
        for _ in 1..fields {
            pointers.push(self.array(&[]));
        }
        let mut body = words(&pointers);
        body.push(u8::from(is_module));
        let root = self.object(fields, 0, &body);
        self.data[..8].copy_from_slice(&root.to_le_bytes());
        self.file()
    }

    /// The header and the data.
    fn file(&self) -> Vec<u8> {
        let mut file = b"olean".to_vec();
        file.push(self.version);
        file.push(0);
        let mut lean_version = [0; 33];
        lean_version[..6].copy_from_slice(b"4.99.0");
        file.extend_from_slice(&lean_version);
        file.extend_from_slice(&[b'a'; 40]);
        file.extend_from_slice(&BASE.to_le_bytes());
        if self.version != 2 {
            file.extend_from_slice(&(self.data.len() as u64).to_le_bytes());
        }
        file.extend_from_slice(&self.data);
        if self.version != 2 {
            // No closure offsets and no libraries.
            file.extend_from_slice(&[0; 8]);
        }
        file
    }
}

fn words(values: &[u64]) -> Vec<u8> {
    values
        .iter()
        .flat_map(|value| value.to_le_bytes())
        .collect()
}

fn imports() -> Vec<Import> {
    vec![
        Import::new(Name::from_strs(["Init"])),
        Import {
            module: Name::parse("Mathlib.«a b».3"),
            import_all: true,
            is_exported: false,
            is_meta: true,
        },
        Import::new(Name::anonymous()),
    ]
}

#[test]
fn reads_each_version() {
    for version in VERSIONS {
        for is_module in [false, true] {
            let file = Builder::new(version).module(&imports(), is_module);
            let olean = read(&file).unwrap();
            assert_eq!(olean.header.version, version);
            assert_eq!(olean.header.lean_version, "4.99.0");
            assert_eq!(olean.header.githash, "a".repeat(40));
            assert_eq!(olean.header.base_addr, BASE);
            assert_eq!(olean.imports, imports());
            assert_eq!(olean.is_module, is_module);
        }
    }
}

#[test]
fn header_errors() {
    let file = Builder::new(2).module(&imports(), false);
    assert_eq!(read_header(&file[..HEADER_LEN - 1]), Err(Error::NotOlean));
    let mut wrong = file.clone();
    wrong[0] = b'O';
    assert_eq!(read(&wrong), Err(Error::NotOlean));
    let mut wrong = file;
    wrong[5] = 3;
    let error = read(&wrong).unwrap_err();
    assert_eq!(
        error,
        Error::UnknownVersion {
            version: 3,
            lean_version: "4.99.0".into()
        }
    );
    let diagnostic = error.to_diagnostic("A.olean");
    assert_eq!(
        diagnostic.causes()[0],
        "the file has olean version 3 from Lean 4.99.0, and zan reads only versions 2, 4 and 5"
    );
}

#[test]
fn data_errors() {
    let message = |file: &[u8]| match read(file) {
        Err(Error::Malformed { message, .. }) => message,
        other => panic!("{other:?}"),
    };

    // The data size is larger than the file.
    let mut file = Builder::new(4).module(&imports(), false);
    file.truncate(file.len() - 9);
    assert_eq!(
        message(&file),
        format!("the data size {} is larger than the file", file.len() - 95)
    );

    // The root pointer is outside the data.
    let mut file = Builder::new(2).module(&imports(), false);
    file[88..96].copy_from_slice(&8u64.to_le_bytes());
    assert_eq!(
        message(&file),
        "the pointer 0x8 is not in the data of the file"
    );

    // The root is an array.
    let mut builder = Builder::new(2);
    let root = builder.array(&[]);
    builder.data[..8].copy_from_slice(&root.to_le_bytes());
    assert_eq!(
        message(&builder.file()),
        "the root object is not module data"
    );

    // A name part points to itself.
    let mut builder = Builder::new(5);
    let text = builder.string("A");
    let address = BASE + builder.start() + builder.data.len() as u64;
    let name = builder.object(2, 1, &words(&[address, text, 0]));
    assert_eq!(name, address);
    let mut body = words(&[name]);
    body.extend_from_slice(&[0, 1, 0]);
    let import = builder.object(1, 0, &body);
    let array = builder.array(&[import]);
    let empty = builder.array(&[]);
    let mut body = words(&[array, empty, empty, empty, empty, empty, empty]);
    body.push(0);
    let root = builder.object(7, 0, &body);
    builder.data[..8].copy_from_slice(&root.to_le_bytes());
    assert_eq!(message(&builder.file()), "a name has a cycle");

    // A boolean is 2.
    let file = Builder::new(2).module(&[], false);
    let mut wrong = file.clone();
    let last = wrong.len() - 8;
    wrong[last] = 2;
    assert_eq!(message(&wrong), "the boolean 2 is not 0 or 1");
}

#[test]
fn diagnostics() {
    let error = Error::Malformed {
        offset: 96,
        message: "the root object is not module data".into(),
    };
    assert_eq!(error.code(), zan_errors::Code::OleanMismatch);
    assert_eq!(
        error.to_string(),
        "byte 96: the root object is not module data"
    );
    let diagnostic = error.to_diagnostic("A.olean");
    assert_eq!(diagnostic.message(), "Cannot read A.olean");
    assert_eq!(
        diagnostic.causes(),
        ["the data at byte 96 is not valid: the root object is not module data"]
    );
}
