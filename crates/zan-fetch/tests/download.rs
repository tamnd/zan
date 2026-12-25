//! Downloads from a local server that fails in controlled ways.

mod common;
#[path = "../../zan-http/tests/common/server.rs"]
mod server;

use std::time::Duration;

use common::{Tar, zstd};
use server::{Reply, Server, noise};
use zan_errors::Code;
use zan_fetch::{Error, Expected, ExtractOptions, Sha256};
use zan_http::{Client, Config, ErrorKind};

fn client(config: Config) -> Client {
    Client::new(Config {
        allow_http: true,
        backoff_base: Duration::from_millis(1),
        backoff_max: Duration::from_millis(5),
        ..config
    })
    .unwrap()
}

fn options() -> ExtractOptions {
    ExtractOptions {
        case_insensitive: false,
        ..ExtractOptions::default()
    }
}

/// An archive of about 3 MiB that zstd cannot make much smaller.
fn archive() -> (Vec<u8>, Vec<u8>) {
    let big = noise(3 << 20, 42);
    let tar = Tar::new()
        .dir("lean-4.0.0/")
        .dir("lean-4.0.0/bin/")
        .exe("lean-4.0.0/bin/lean", b"#!/bin/sh\n")
        .file("lean-4.0.0/lib/big.olean", &big)
        .finish();
    (zstd(&tar), big)
}

fn expected(archive: &[u8]) -> Expected {
    Expected {
        sha256: Some(Sha256::of(archive)),
        size: Some(archive.len() as u64),
    }
}

#[test]
fn resumes_and_verifies() {
    let (archive, big) = archive();
    assert!(archive.len() > 3 << 20);
    let file = archive.clone();
    let server = Server::start(move |i, request| {
        let reply = Reply::file(&file, Some("\"lean\""), request);
        if i < 2 { reply.cut(1 << 20) } else { reply }
    });
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("t");
    let unpacked = zan_fetch::download(
        &client(Config::default()),
        &server.url("/lean.tar.zst"),
        &dest,
        &expected(&archive),
        &options(),
    )
    .unwrap();
    assert_eq!(unpacked.size, archive.len() as u64);
    assert_eq!(unpacked.summary.files, 2);
    assert!(std::fs::read(dest.join("lib/big.olean")).unwrap() == big);
    let requests = server.requests();
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[1].header("range"), Some("bytes=1048576-"));
    assert_eq!(requests[2].header("range"), Some("bytes=2097152-"));
}

#[test]
fn downloads_again_after_a_bad_copy() {
    let (archive, _) = archive();
    let good = archive.clone();
    let server = Server::start(move |i, _| {
        let mut body = good.clone();
        if i == 0 {
            let at = body.len() - 100;
            body[at] ^= 0xff;
        }
        Reply::ok(&body)
    });
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("t");
    zan_fetch::download(
        &client(Config::default()),
        &server.url("/a.tar.zst"),
        &dest,
        &expected(&archive),
        &options(),
    )
    .unwrap();
    assert_eq!(server.requests().len(), 2);
    assert!(dest.join("bin/lean").is_file());
}

/// The server answers the request for the rest with a `416` for a
/// different size, so the body cannot continue. zan downloads the archive
/// again from the first byte.
#[test]
fn downloads_again_when_the_rest_cannot_come() {
    let (archive, _) = archive();
    let file = archive.clone();
    let server = Server::start(move |i, request| match i {
        0 => Reply::file(&file, Some("\"lean\""), request).cut(1 << 20),
        1 => Reply::status(416).header("Content-Range", "bytes */1"),
        _ => Reply::file(&file, Some("\"lean\""), request),
    });
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("t");
    zan_fetch::download(
        &client(Config::default()),
        &server.url("/a.tar.zst"),
        &dest,
        &expected(&archive),
        &options(),
    )
    .unwrap();
    let requests = server.requests();
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[1].header("range"), Some("bytes=1048576-"));
    assert_eq!(requests[2].header("range"), None);
    assert!(dest.join("bin/lean").is_file());
}

#[test]
fn second_bad_copy_is_an_error() {
    let (archive, _) = archive();
    let wrong = noise(1000, 7);
    let mut bad = archive.clone();
    let at = bad.len() - 100;
    bad[at] ^= 0xff;
    let cases: [(Vec<u8>, &[Code]); 2] = [
        (bad, &[Code::VerifyFailed, Code::ChecksumMismatch]),
        (wrong, &[Code::VerifyFailed]),
    ];
    for (body, codes) in cases {
        let server = Server::start(move |_, _| Reply::ok(&body));
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("t");
        let e = zan_fetch::download(
            &client(Config::default()),
            &server.url("/a.tar.zst"),
            &dest,
            &Expected {
                sha256: Some(Sha256::of(&archive)),
                size: None,
            },
            &options(),
        )
        .unwrap_err();
        assert!(codes.contains(&e.code()), "{e:?}");
        assert_eq!(server.requests().len(), 2);
        assert!(!dest.exists());
    }
}

#[test]
fn html_page_is_detected() {
    let server = Server::start(|_, _| {
        Reply::ok(b"<!DOCTYPE html><html><body>Sign in to the proxy</body></html>")
    });
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("t");
    let e = zan_fetch::download(
        &client(Config::default()),
        &server.url("/a.tar.zst"),
        &dest,
        &Expected::default(),
        &options(),
    )
    .unwrap_err();
    assert!(matches!(e, Error::Html), "{e:?}");
    assert_eq!(e.code(), Code::VerifyFailed);
}

#[test]
fn http_errors_keep_their_code() {
    let server = Server::start(|_, _| Reply::status(404));
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("t");
    let e = zan_fetch::download(
        &client(Config::default()),
        &server.url("/missing.tar.zst"),
        &dest,
        &Expected::default(),
        &options(),
    )
    .unwrap_err();
    let Error::Http(http) = &e else {
        panic!("{e:?}")
    };
    assert_eq!(http.kind(), &ErrorKind::NotFound(404));
    assert_eq!(e.code(), Code::RequestFailed);
    assert_eq!(server.requests().len(), 1);
    assert!(!dest.exists());
}

#[test]
fn failure_in_the_middle_keeps_the_http_error() {
    let (archive, _) = archive();
    let server = Server::start(move |_, _| Reply::ok(&archive).cut(1 << 20));
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("t");
    let e = zan_fetch::download(
        &client(Config {
            attempts: 2,
            ..Config::default()
        }),
        &server.url("/a.tar.zst"),
        &dest,
        &Expected::default(),
        &options(),
    )
    .unwrap_err();
    let Error::Http(http) = &e else {
        panic!("{e:?}")
    };
    assert!(
        matches!(http.kind(), ErrorKind::Truncated | ErrorKind::Transport),
        "{:?}",
        http.kind()
    );
    assert_eq!(e.code(), Code::RequestFailed);
    assert!(!dest.exists());
}

#[test]
fn too_large_stops_the_download() {
    let (archive, _) = archive();
    let size = archive.len() as u64 - 1;
    let server = Server::start(move |_, _| Reply::ok(&archive));
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("t");
    let e = zan_fetch::download(
        &client(Config::default()),
        &server.url("/a.tar.zst"),
        &dest,
        &Expected {
            sha256: None,
            size: Some(size),
        },
        &options(),
    )
    .unwrap_err();
    let Error::Http(http) = &e else {
        panic!("{e:?}")
    };
    assert_eq!(http.kind(), &ErrorKind::TooLarge(size));
    assert_eq!(server.requests().len(), 1);
    assert!(!dest.exists());
}

#[test]
fn offline_writes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("t");
    let e = zan_fetch::download(
        &client(Config {
            offline: true,
            ..Config::default()
        }),
        "https://releases.lean-lang.org/lean4/v4.0.0/lean.tar.zst",
        &dest,
        &Expected::default(),
        &options(),
    )
    .unwrap_err();
    assert_eq!(e.code(), Code::OfflineMissing);
    assert!(!dest.exists());
}

/// [`zan_fetch::download_file`] from `server`.
fn to_file(server: &Server, dest: &std::path::Path, expected: &Expected) -> Result<(), Error> {
    let client = client(Config::default());
    zan_fetch::download_file(
        &client,
        &server.url("/a.tar.zst"),
        dest,
        expected,
        &mut |_| {},
    )
}

#[test]
fn a_file_resumes_and_verifies() {
    let (archive, _) = archive();
    let file = archive.clone();
    let server = Server::start(move |i, request| {
        let reply = Reply::file(&file, Some("\"lean\""), request);
        if i < 2 { reply.cut(1 << 20) } else { reply }
    });
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("a");
    std::fs::write(&dest, noise(5 << 20, 1)).unwrap();
    to_file(&server, &dest, &expected(&archive)).unwrap();
    assert!(std::fs::read(&dest).unwrap() == archive);
    assert_eq!(server.requests().len(), 3);
}

/// zan downloads a bad copy one more time, and then keeps nothing.
#[test]
fn a_bad_file() {
    let (archive, _) = archive();
    let mut bad = archive.clone();
    let last = bad.len() - 1;
    bad[last] ^= 1;
    let html = b"<html><body>Sign in to the proxy</body></html>".to_vec();
    let short = archive[..last].to_vec();
    for (body, code) in [
        (bad, Code::ChecksumMismatch),
        (short, Code::VerifyFailed),
        (html, Code::VerifyFailed),
        (Vec::new(), Code::VerifyFailed),
    ] {
        let (good, sent) = (archive.clone(), body.clone());
        let server = Server::start(move |i, _| Reply::ok(if i == 0 { &sent } else { &good }));
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("a");
        to_file(&server, &dest, &expected(&archive)).unwrap();
        assert!(std::fs::read(&dest).unwrap() == archive);
        assert_eq!(server.requests().len(), 2);

        let server = Server::start(move |_, _| Reply::ok(&body));
        let e = to_file(&server, &dest, &expected(&archive)).unwrap_err();
        assert_eq!(e.code(), code, "{e:?}");
        assert_eq!(server.requests().len(), 2);
        assert!(!dest.exists());
    }
}

#[test]
fn a_file_that_is_too_large() {
    let (archive, _) = archive();
    let mut more = archive.clone();
    more.push(0);
    let server = Server::start(move |_, _| Reply::ok(&more));
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("a");
    let e = to_file(&server, &dest, &expected(&archive)).unwrap_err();
    let Error::Http(http) = &e else {
        panic!("{e:?}")
    };
    assert_eq!(http.kind(), &ErrorKind::TooLarge(archive.len() as u64));
    assert!(!dest.exists());
}
