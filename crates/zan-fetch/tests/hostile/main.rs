//! The hostile archive corpus.
//!
//! Each case is built in code. Each tar case runs two times: as a raw tar
//! through `extract`, and compressed with zstd through `unpack`. A case
//! passes when zan gives the expected error and writes nothing outside the
//! destination. After `unpack` fails, the destination must not exist.

#[path = "../common/mod.rs"]
mod common;

use std::fs;
use std::path::Path;

use common::{Entry, Magic, Tar, fix_checksum, zstd, zstd_huge_window};
use zan_errors::Code;
use zan_fetch::tar::TarErrorKind;
use zan_fetch::{Error, Expected, ExtractOptions, LimitKind, Limits, Reason, Sha256, ZSTD_MAGIC};

type Check = fn(&Error) -> bool;

struct Case {
    name: &'static str,
    archive: Vec<u8>,
    options: ExtractOptions,
    check: Check,
}

fn case(name: &'static str, archive: Vec<u8>, check: Check) -> Case {
    Case {
        name,
        archive,
        options: options(false),
        check,
    }
}

fn options(case_insensitive: bool) -> ExtractOptions {
    ExtractOptions {
        case_insensitive,
        ..ExtractOptions::default()
    }
}

fn reason(e: &Error) -> Option<&Reason> {
    match e {
        Error::Unsafe(u) => Some(&u.reason),
        _ => None,
    }
}

fn tar_kind(e: &Error) -> Option<&TarErrorKind> {
    match e {
        Error::Tar(t) => Some(t.kind()),
        _ => None,
    }
}

macro_rules! is_reason {
    ($pat:pat) => {
        |e: &Error| matches!(reason(e), Some($pat))
    };
}

macro_rules! is_tar {
    ($pat:pat) => {
        |e: &Error| matches!(tar_kind(e), Some($pat))
    };
}

/// A tar with the top directory `t/` and one file, then the given entries.
fn base() -> Tar {
    Tar::new().dir("t/").file("t/ok", b"ok")
}

fn header_with(entry: &Entry, edit: impl FnOnce(&mut [u8; 512])) -> Vec<u8> {
    let mut h = entry.header();
    edit(&mut h);
    fix_checksum(&mut h);
    h.to_vec()
}

#[allow(clippy::too_many_lines)]
fn tar_cases() -> Vec<Case> {
    let long = "a/".repeat(2100);
    vec![
        // Paths.
        case(
            "absolute path",
            base().file("/etc/passwd", b"x").finish(),
            is_reason!(Reason::Absolute),
        ),
        case(
            "absolute path in top",
            base().file("/t/a", b"x").finish(),
            is_reason!(Reason::Absolute),
        ),
        case(
            "dot dot",
            base().file("t/../x", b"x").finish(),
            is_reason!(Reason::DotComponent),
        ),
        case(
            "dot dot deep",
            base().file("t/a/../../b", b"x").finish(),
            is_reason!(Reason::DotComponent),
        ),
        case(
            "dot dot first",
            Tar::new().file("../x", b"x").finish(),
            is_reason!(Reason::DotComponent),
        ),
        case(
            "dot in middle",
            base().file("t/./a", b"x").finish(),
            is_reason!(Reason::DotComponent),
        ),
        case(
            "dot first",
            Tar::new().file("./t/a", b"x").finish(),
            is_reason!(Reason::DotComponent),
        ),
        case(
            "empty component",
            base().file("t//a", b"x").finish(),
            is_reason!(Reason::EmptyComponent),
        ),
        case(
            "trailing slash on file",
            base().file("t/a/", b"x").finish(),
            is_reason!(Reason::EmptyComponent),
        ),
        case(
            "backslash",
            base().file("t/a\\..\\..\\x", b"x").finish(),
            is_reason!(Reason::Backslash),
        ),
        case(
            "drive in path",
            base().file("t/C:/x", b"x").finish(),
            is_reason!(Reason::Colon),
        ),
        case(
            "drive at top",
            Tar::new().file("C:/x", b"x").finish(),
            is_reason!(Reason::Colon),
        ),
        case(
            "data stream",
            base().file("t/file.txt:stream", b"x").finish(),
            is_reason!(Reason::Colon),
        ),
        case(
            "trailing dot",
            base().file("t/a.", b"x").finish(),
            is_reason!(Reason::TrailingDotOrSpace),
        ),
        case(
            "trailing space",
            base().file("t/a ", b"x").finish(),
            is_reason!(Reason::TrailingDotOrSpace),
        ),
        case(
            "reserved CON",
            base().file("t/CON", b"x").finish(),
            is_reason!(Reason::Reserved),
        ),
        case(
            "reserved con.txt",
            base().file("t/con.txt", b"x").finish(),
            is_reason!(Reason::Reserved),
        ),
        case(
            "reserved Lpt9.h",
            base().file("t/Lpt9.h", b"x").finish(),
            is_reason!(Reason::Reserved),
        ),
        case(
            "reserved aux dir",
            base().dir("t/aux/").finish(),
            is_reason!(Reason::Reserved),
        ),
        case(
            "reserved com1 parent",
            base().file("t/com1/x", b"x").finish(),
            is_reason!(Reason::Reserved),
        ),
        case(
            "short name",
            base().file("t/PROGRA~1", b"x").finish(),
            is_reason!(Reason::ShortName),
        ),
        case(
            "short name with extension",
            base().file("t/abc~12.txt", b"x").finish(),
            is_reason!(Reason::ShortName),
        ),
        // Structure.
        case(
            "second top",
            base().file("u/a", b"x").finish(),
            is_reason!(Reason::SecondTop(_)),
        ),
        case(
            "file at root",
            Tar::new().file("t", b"x").finish(),
            is_reason!(Reason::NotDirectoryAtRoot),
        ),
        case(
            "symlink at root",
            Tar::new().symlink("t", "x").finish(),
            is_reason!(Reason::NotDirectoryAtRoot),
        ),
        case(
            "duplicate file",
            base().file("t/a", b"1").file("t/a", b"2").finish(),
            is_reason!(Reason::Duplicate),
        ),
        case(
            "duplicate dir",
            base().dir("t/d/").dir("t/d/").finish(),
            is_reason!(Reason::Duplicate),
        ),
        case(
            "file then dir",
            base().file("t/a", b"1").dir("t/a/").finish(),
            is_reason!(Reason::Duplicate),
        ),
        case(
            "file then child",
            base().file("t/a", b"1").file("t/a/b", b"2").finish(),
            is_reason!(Reason::NotADirectory(_)),
        ),
        case(
            "child then file",
            base().file("t/a/b", b"1").file("t/a", b"2").finish(),
            is_reason!(Reason::NotADirectory(_)),
        ),
        Case {
            options: options(true),
            ..case(
                "case collision",
                base()
                    .file("t/Readme", b"1")
                    .file("t/README", b"2")
                    .finish(),
                is_reason!(Reason::Collision(_)),
            )
        },
        Case {
            options: options(true),
            ..case(
                "NFC collision",
                base()
                    .file("t/\u{e9}", b"1")
                    .file("t/e\u{301}", b"2")
                    .finish(),
                is_reason!(Reason::Collision(_)),
            )
        },
        Case {
            options: options(true),
            ..case(
                "case collision in dirs",
                base().dir("t/Lib/").dir("t/lib/").finish(),
                is_reason!(Reason::Collision(_)),
            )
        },
        // Symlinks.
        case(
            "symlink escape",
            base().symlink("t/l", "../x").finish(),
            is_reason!(Reason::SymlinkEscape),
        ),
        case(
            "symlink escape deep",
            base().symlink("t/d/l", "../../x").finish(),
            is_reason!(Reason::SymlinkEscape),
        ),
        case(
            "symlink escape after name",
            base().symlink("t/l", "a/../../x").finish(),
            is_reason!(Reason::SymlinkEscape),
        ),
        case(
            "symlink absolute",
            base().symlink("t/l", "/etc/passwd").finish(),
            is_reason!(Reason::SymlinkAbsolute),
        ),
        case(
            "symlink backslash",
            base().symlink("t/l", "..\\x").finish(),
            is_reason!(Reason::SymlinkBadTarget),
        ),
        case(
            "symlink drive",
            base().symlink("t/l", "C:x").finish(),
            is_reason!(Reason::SymlinkBadTarget),
        ),
        case(
            "symlink chain escape",
            base()
                .dir("t/d/")
                .dir("t/d/e/")
                .symlink("t/d/e/s", "../..")
                .symlink("t/d/e/l", "s/../x")
                .finish(),
            is_reason!(Reason::SymlinkEscape),
        ),
        case(
            "symlink loop",
            base().symlink("t/a", "b").symlink("t/b", "a").finish(),
            is_reason!(Reason::SymlinkLoop),
        ),
        case(
            "write through symlink",
            base()
                .dir("t/d/")
                .symlink("t/l", "d")
                .file("t/l/x", b"x")
                .finish(),
            is_reason!(Reason::ThroughSymlink(_)),
        ),
        case(
            "write through later symlink",
            base().file("t/l/x", b"x").symlink("t/l", "d").finish(),
            is_reason!(Reason::ThroughSymlink(_)),
        ),
        case(
            "write through dot symlink",
            base().symlink("t/l", ".").file("t/l/x", b"x").finish(),
            is_reason!(Reason::ThroughSymlink(_)),
        ),
        case(
            "symlink over file",
            base().file("t/a", b"x").symlink("t/a", "ok").finish(),
            is_reason!(Reason::Duplicate),
        ),
        // Entry types.
        case(
            "hard link",
            base()
                .entry(Entry {
                    link: b"t/ok".to_vec(),
                    ..Entry::new("t/h", b'1')
                })
                .finish(),
            is_tar!(TarErrorKind::Unsupported("hard link")),
        ),
        case(
            "character device",
            base().of_type("t/c", b'3').finish(),
            is_tar!(TarErrorKind::Unsupported("character device")),
        ),
        case(
            "block device",
            base().of_type("t/b", b'4').finish(),
            is_tar!(TarErrorKind::Unsupported("block device")),
        ),
        case(
            "FIFO",
            base().of_type("t/f", b'6').finish(),
            is_tar!(TarErrorKind::Unsupported("FIFO")),
        ),
        case(
            "contiguous file",
            base().of_type("t/c", b'7').finish(),
            is_tar!(TarErrorKind::Unsupported("contiguous file")),
        ),
        case(
            "GNU sparse file",
            base().of_type("t/s", b'S').finish(),
            is_tar!(TarErrorKind::Unsupported("GNU sparse file")),
        ),
        case(
            "unknown type",
            base().of_type("t/z", b'Z').finish(),
            is_tar!(TarErrorKind::Unsupported("unknown type")),
        ),
        // PAX and GNU names.
        case(
            "PAX path with dot dot",
            base()
                .pax(&[("path", b"t/../../x")])
                .file("t/fine", b"x")
                .finish(),
            is_reason!(Reason::DotComponent),
        ),
        case(
            "PAX path absolute",
            base()
                .pax(&[("path", b"/etc/x")])
                .file("t/fine", b"x")
                .finish(),
            is_reason!(Reason::Absolute),
        ),
        case(
            "PAX linkpath escape",
            base()
                .pax(&[("linkpath", b"../../x")])
                .symlink("t/l", "ok")
                .finish(),
            is_reason!(Reason::SymlinkEscape),
        ),
        case(
            "PAX path wins over GNU name",
            base()
                .gnu_long(b'L', b"t/gnu")
                .pax(&[("path", b"t/../x")])
                .file("t/fine", b"x")
                .finish(),
            is_reason!(Reason::DotComponent),
        ),
        case(
            "GNU long name with dot dot",
            base()
                .gnu_long(b'L', b"t/../../x")
                .file("t/fine", b"x")
                .finish(),
            is_reason!(Reason::DotComponent),
        ),
        case(
            "GNU long link escape",
            base()
                .gnu_long(b'K', b"../../../x")
                .symlink("t/l", "ok")
                .finish(),
            is_reason!(Reason::SymlinkEscape),
        ),
        case(
            "path not UTF-8",
            base()
                .entry(Entry::file(b"t/\xff\xfe".as_slice(), b"x"))
                .finish(),
            is_tar!(TarErrorKind::BadPath("is not valid UTF-8")),
        ),
        case(
            "PAX path with NUL",
            base()
                .pax(&[("path", b"t/a\0b")])
                .file("t/fine", b"x")
                .finish(),
            is_tar!(TarErrorKind::BadPath(_)),
        ),
        case(
            "PAX path too long",
            base()
                .pax(&[("path", long.as_bytes())])
                .file("t/fine", b"x")
                .finish(),
            is_tar!(TarErrorKind::BadPath(_)),
        ),
        case(
            "GNU long name too long",
            base()
                .gnu_long(b'L', long.as_bytes())
                .file("t/fine", b"x")
                .finish(),
            is_tar!(TarErrorKind::BadPath(_)),
        ),
        case(
            "PAX header too large",
            base()
                .entry(Entry {
                    size: Some(2 << 20),
                    ..Entry::new("PaxHeaders/x", b'x')
                })
                .finish(),
            is_tar!(TarErrorKind::BadPax(_)),
        ),
        case(
            "PAX bad length",
            base()
                .pax_raw(b'x', b"99 path=t/a\n".to_vec())
                .file("t/fine", b"x")
                .finish(),
            is_tar!(TarErrorKind::BadPax(_)),
        ),
        case(
            "PAX length not a number",
            base()
                .pax_raw(b'x', b"+5 a=\n".to_vec())
                .file("t/fine", b"x")
                .finish(),
            is_tar!(TarErrorKind::BadPax(_)),
        ),
        case(
            "PAX record without new line",
            base()
                .pax_raw(b'x', b"11 path=t/a".to_vec())
                .file("t/fine", b"x")
                .finish(),
            is_tar!(TarErrorKind::BadPax(_)),
        ),
        case(
            "PAX record without key",
            base()
                .pax_raw(b'x', b"8 path\n\n".to_vec())
                .file("t/fine", b"x")
                .finish(),
            is_tar!(TarErrorKind::BadPax(_)),
        ),
        case(
            "PAX bad size",
            base()
                .pax(&[("size", b"12x")])
                .file("t/fine", b"x")
                .finish(),
            is_tar!(TarErrorKind::BadPax(_)),
        ),
        case(
            "PAX global bad record",
            base().pax_raw(b'g', b"7 a=b".to_vec()).finish(),
            is_tar!(TarErrorKind::BadPax(_)),
        ),
        case(
            "PAX then end",
            base().pax(&[("path", b"t/a")]).finish(),
            is_tar!(TarErrorKind::DanglingExtension),
        ),
        case(
            "GNU long name then end",
            base().gnu_long(b'L', b"t/a").finish(),
            is_tar!(TarErrorKind::DanglingExtension),
        ),
        // Headers.
        case(
            "bad checksum",
            base()
                .entry(Entry {
                    bad_checksum: true,
                    ..Entry::file("t/a", b"x")
                })
                .finish(),
            is_tar!(TarErrorKind::BadChecksum),
        ),
        case(
            "V7 header",
            base()
                .entry(Entry {
                    magic: Magic::V7,
                    ..Entry::file("t/a", b"x")
                })
                .finish(),
            is_tar!(TarErrorKind::BadMagic),
        ),
        case(
            "size not octal",
            base()
                .raw(&header_with(&Entry::file("t/a", b""), |h| {
                    h[124..136].copy_from_slice(b"0000000abc\0\0");
                }))
                .finish(),
            is_tar!(TarErrorKind::BadNumber("size")),
        ),
        case(
            "negative base-256 size",
            base()
                .raw(&header_with(&Entry::file("t/a", b""), |h| {
                    h[124..136].fill(0xff);
                }))
                .finish(),
            is_tar!(TarErrorKind::BadNumber("size")),
        ),
        case(
            "mode empty",
            base()
                .raw(&header_with(&Entry::file("t/a", b""), |h| {
                    h[100..108].fill(0);
                }))
                .finish(),
            is_tar!(TarErrorKind::BadNumber("mode")),
        ),
        case(
            "directory with data",
            base()
                .entry(Entry {
                    data: b"x".to_vec(),
                    ..Entry::dir("t/d/")
                })
                .finish(),
            is_tar!(TarErrorKind::NonZeroSize),
        ),
        case(
            "symlink without target",
            base().symlink("t/l", "").finish(),
            is_tar!(TarErrorKind::MissingLink),
        ),
        // Truncation and trailing data.
        case(
            "truncated data",
            base()
                .entry(Entry {
                    size: Some(1000),
                    ..Entry::file("t/a", &[b'x'; 100])
                })
                .unterminated(),
            is_tar!(TarErrorKind::Truncated),
        ),
        case(
            "truncated header",
            base()
                .raw(&Entry::file("t/a", b"x").header()[..300])
                .unterminated(),
            is_tar!(TarErrorKind::Truncated),
        ),
        case(
            "no end marker",
            base().unterminated(),
            is_tar!(TarErrorKind::Truncated),
        ),
        case(
            "lone zero block",
            base().raw(&[0u8; 512]).unterminated(),
            is_tar!(TarErrorKind::Truncated),
        ),
        case(
            "entry after lone zero block",
            base().raw(&[0u8; 512]).file("t/a", b"x").finish(),
            is_tar!(TarErrorKind::TrailingData),
        ),
        case(
            "data after end marker",
            {
                let mut v = base().finish();
                v.extend_from_slice(b"garbage");
                v
            },
            is_tar!(TarErrorKind::TrailingData),
        ),
        case(
            "too many zeros after end",
            {
                let mut v = base().finish();
                v.resize(v.len() + (2 << 20), 0);
                v
            },
            is_tar!(TarErrorKind::TrailingData),
        ),
        case("empty archive", Vec::new(), |e| {
            matches!(tar_kind(e), Some(TarErrorKind::Truncated))
                || matches!(e, Error::NotZstd { .. })
        }),
        // Limits.
        case(
            "one petabyte declared size",
            base()
                .entry(Entry {
                    size: Some(1 << 50),
                    ..Entry::file("t/big", b"")
                })
                .unterminated(),
            |e| {
                matches!(
                    e,
                    Error::Limit {
                        kind: LimitKind::EntrySize,
                        ..
                    }
                )
            },
        ),
        Case {
            options: ExtractOptions {
                limits: Limits::exact(3, 100),
                ..options(false)
            },
            ..case(
                "too many entries",
                base().file("t/a", b"1").file("t/b", b"2").finish(),
                |e| {
                    matches!(
                        e,
                        Error::Limit {
                            kind: LimitKind::Entries,
                            ..
                        }
                    )
                },
            )
        },
        Case {
            options: ExtractOptions {
                limits: Limits::exact(100, 10),
                ..options(false)
            },
            ..case(
                "too many bytes",
                base()
                    .file("t/a", b"123456")
                    .file("t/b", b"123456")
                    .finish(),
                |e| {
                    matches!(
                        e,
                        Error::Limit {
                            kind: LimitKind::UnpackedSize,
                            ..
                        }
                    )
                },
            )
        },
    ]
}

fn stream_cases() -> Vec<(&'static str, Vec<u8>, Expected, Check)> {
    let good = zstd(&base().finish());
    let sha = Sha256::of(&good);
    let mut truncated = good.clone();
    truncated.truncate(good.len() - 4);
    let mut two = zstd(&Tar::new().dir("t/").finish());
    two.extend_from_slice(&zstd(&Tar::new().dir("u/").finish()));
    vec![
        (
            "HTML page",
            b"<!DOCTYPE html><html>Sign in</html>".to_vec(),
            Expected::default(),
            |e| matches!(e, Error::Html),
        ),
        (
            "HTML after white space",
            b"\r\n  <html>".to_vec(),
            Expected::default(),
            |e| matches!(e, Error::Html),
        ),
        (
            "gzip instead of zstd",
            vec![0x1f, 0x8b, 0x08, 0, 0, 0],
            Expected::default(),
            |e| matches!(e, Error::NotZstd { .. }),
        ),
        (
            "raw tar instead of zstd",
            base().finish(),
            Expected::default(),
            |e| matches!(e, Error::NotZstd { .. }),
        ),
        ("empty download", Vec::new(), Expected::default(), |e| {
            matches!(e, Error::NotZstd { .. })
        }),
        (
            "zstd window of 2 GiB",
            zstd_huge_window(),
            Expected::default(),
            |e| matches!(e, Error::Read(_)),
        ),
        (
            "truncated zstd stream",
            truncated,
            Expected::default(),
            |e| matches!(e, Error::Read(_) | Error::Tar(_)),
        ),
        (
            "zstd garbage after magic",
            [&ZSTD_MAGIC[..], &[0xff; 32]].concat(),
            Expected::default(),
            |e| matches!(e, Error::Read(_)),
        ),
        (
            "wrong SHA-256",
            good.clone(),
            Expected {
                sha256: Some(Sha256([0; 32])),
                size: None,
            },
            |e| matches!(e, Error::Sha256Mismatch { .. }),
        ),
        (
            "larger than expected",
            good.clone(),
            Expected {
                sha256: Some(sha),
                size: Some(good.len() as u64 - 1),
            },
            |e| matches!(e, Error::TooLarge { .. }),
        ),
        (
            "smaller than expected",
            good.clone(),
            Expected {
                sha256: Some(sha),
                size: Some(good.len() as u64 + 1),
            },
            |e| matches!(e, Error::SizeMismatch { .. }),
        ),
        ("two frames with two tops", two, Expected::default(), |e| {
            matches!(e, Error::Tar(_) | Error::Unsafe(_))
        }),
    ]
}

/// The temporary directory must hold nothing but `dest`, if anything.
fn assert_contained(root: &Path, name: &str) {
    for entry in fs::read_dir(root).unwrap() {
        let entry = entry.unwrap();
        assert_eq!(
            entry.file_name(),
            "dest",
            "{name}: wrote outside the destination"
        );
    }
}

#[test]
fn corpus_is_large_enough() {
    assert!(tar_cases().len() + stream_cases().len() >= 60);
}

#[test]
fn hostile_tar_through_extract() {
    for case in tar_cases() {
        let root = tempfile::tempdir().unwrap();
        let dest = root.path().join("dest");
        let result = zan_fetch::extract(&case.archive[..], &dest, &case.options);
        let error = match result {
            Ok(summary) => panic!("{}: accepted, {summary:?}", case.name),
            Err(e) => e,
        };
        assert!(
            (case.check)(&error),
            "{}: wrong error: {error:?}",
            case.name
        );
        assert_contained(root.path(), case.name);
    }
}

#[test]
fn hostile_tar_through_unpack() {
    for case in tar_cases() {
        let root = tempfile::tempdir().unwrap();
        let dest = root.path().join("dest");
        let compressed = zstd(&case.archive);
        let result = zan_fetch::unpack(&compressed[..], &dest, &Expected::default(), &case.options);
        let error = match result {
            Ok(unpacked) => panic!("{}: accepted, {unpacked:?}", case.name),
            Err(e) => e,
        };
        assert!(
            (case.check)(&error),
            "{}: wrong error: {error:?}",
            case.name
        );
        assert!(
            !dest.exists(),
            "{}: the destination was not deleted",
            case.name
        );
        assert_contained(root.path(), case.name);
    }
}

#[test]
fn hostile_streams() {
    for (name, data, expected, check) in stream_cases() {
        let root = tempfile::tempdir().unwrap();
        let dest = root.path().join("dest");
        let result = zan_fetch::unpack(&data[..], &dest, &expected, &options(false));
        let error = match result {
            Ok(unpacked) => panic!("{name}: accepted, {unpacked:?}"),
            Err(e) => e,
        };
        assert!(check(&error), "{name}: wrong error: {error:?}");
        assert!(!dest.exists(), "{name}: the destination was not deleted");
    }
}

#[test]
fn error_codes() {
    let html = Error::Html;
    assert_eq!(html.code(), Code::VerifyFailed);
    assert_eq!(
        html.to_string(),
        "received HTML instead of an archive; is a proxy intercepting?"
    );
    for case in tar_cases() {
        let root = tempfile::tempdir().unwrap();
        let error = zan_fetch::extract(&case.archive[..], &root.path().join("dest"), &case.options)
            .unwrap_err();
        let code = error.code();
        assert!(
            matches!(code, Code::VerifyFailed | Code::UnsafeArchive),
            "{}: {code:?}",
            case.name
        );
        let diagnostic = error.to_diagnostic();
        assert_eq!(diagnostic.code(), code);
        assert_eq!(diagnostic.message(), error.to_string());
    }
    let mismatch = Error::Sha256Mismatch {
        expected: Sha256([0; 32]),
        actual: Sha256([1; 32]),
    };
    assert_eq!(mismatch.code(), Code::ChecksumMismatch);
}
