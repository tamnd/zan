//! The local HTTP server of the stress test, and the toolchains that it
//! serves.
//!
//! The server knows three small toolchains. Most of their files are the same
//! in each release, so the installs share objects in the store. Some
//! requests for an archive fail on purpose: a `503`, a `429` with
//! `Retry-After: 0`, a connection that closes before the reply, or a body
//! that stops in the middle. The client must retry each of these faults.

use std::fmt::Write as _;
use std::io::{self, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

use zan_catalogue::{Asset, Catalogue, Origin, Platform, Release};
use zan_fetch::Sha256;
use zan_version::Channel;

use super::Rng;

/// The versions of the toolchains.
pub(super) const VERSIONS: [&str; 3] = ["4.0.0", "4.1.0", "4.2.0"];

/// The number of library files in each toolchain.
const LIBRARY_FILES: u32 = 24;

/// The faults, in one hundredth of the archive requests: `503`, `429`,
/// closed connection, short body.
const FAULTS: [u64; 4] = [3, 2, 2, 3];

/// The number of requests and faults of a server.
#[derive(Debug, Default)]
pub(super) struct Counts {
    /// The requests.
    pub(super) requests: AtomicU64,
    /// The requests that got a fault.
    pub(super) faults: AtomicU64,
}

/// A running server. It stops with the driver process.
#[derive(Debug)]
pub(super) struct Server {
    /// The port on `127.0.0.1`.
    pub(super) port: u16,
    /// The counts.
    pub(super) counts: Arc<Counts>,
}

/// Start the server on a free port. With `faults`, some archive requests
/// fail. The seed chooses which.
pub(super) fn start(seed: u64, faults: bool) -> io::Result<Server> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let port = listener.local_addr()?.port();
    let archives: Arc<Vec<Archive>> = Arc::new(
        VERSIONS
            .iter()
            .map(|v| {
                let body = archive(v);
                let etag = format!("\"{}\"", Sha256::of(&body));
                Archive {
                    path: path(v),
                    body,
                    etag,
                }
            })
            .collect(),
    );
    let counts = Arc::new(Counts::default());
    let rng = Arc::new(Mutex::new(Rng::new(seed)));
    let shared = Arc::clone(&counts);
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { continue };
            let archives = Arc::clone(&archives);
            let counts = Arc::clone(&shared);
            let rng = Arc::clone(&rng);
            thread::spawn(move || {
                // A worker that is killed in the middle of a download closes
                // the connection. That is not an error of the server.
                let _ = serve(stream, &archives, &counts, faults.then_some(&*rng));
            });
        }
    });
    Ok(Server { port, counts })
}

/// An archive that the server sends.
#[derive(Debug)]
struct Archive {
    path: String,
    body: Vec<u8>,
    etag: String,
}

/// The URL path of the archive of a version.
fn path(version: &str) -> String {
    format!("/v{version}/lean-{version}-linux.tar.zst")
}

/// Answer one request on a connection, then close it.
fn serve(
    mut stream: TcpStream,
    archives: &[Archive],
    counts: &Counts,
    rng: Option<&Mutex<Rng>>,
) -> io::Result<()> {
    let head = read_head(&mut stream)?;
    counts.requests.fetch_add(1, Ordering::Relaxed);
    let mut lines = head.lines();
    let target = lines
        .next()
        .and_then(|line| line.split(' ').nth(1))
        .unwrap_or("/")
        .to_owned();
    let range = lines.find_map(|line| {
        let (name, value) = line.split_once(':')?;
        if !name.eq_ignore_ascii_case("range") {
            return None;
        }
        value
            .trim()
            .strip_prefix("bytes=")?
            .strip_suffix('-')?
            .parse::<usize>()
            .ok()
    });
    let Some(Archive { body, etag, .. }) = archives.iter().find(|a| a.path == target) else {
        return reply(&mut stream, "404 Not Found", &[], b"not found\n");
    };
    let fault = rng.and_then(|rng| {
        let roll = rng
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .below(100);
        let mut sum = 0;
        FAULTS.iter().position(|&n| {
            sum += n;
            roll < sum
        })
    });
    if fault.is_some() {
        counts.faults.fetch_add(1, Ordering::Relaxed);
    }
    match fault {
        Some(0) => reply(&mut stream, "503 Service Unavailable", &[], b"busy\n"),
        Some(1) => reply(
            &mut stream,
            "429 Too Many Requests",
            &[("Retry-After", "0")],
            b"slow down\n",
        ),
        Some(2) => Ok(()),
        Some(_) => {
            // Send the full length, then only half of the body.
            let len = body.len().to_string();
            write_head(
                &mut stream,
                "200 OK",
                &[("Content-Length", &len), ("ETag", etag)],
            )?;
            stream.write_all(&body[..body.len() / 2])
        }
        None => match range {
            Some(start) if start < body.len() => {
                let len = (body.len() - start).to_string();
                let content_range = format!("bytes {start}-{}/{}", body.len() - 1, body.len());
                write_head(
                    &mut stream,
                    "206 Partial Content",
                    &[
                        ("Content-Length", &len),
                        ("Content-Range", &content_range),
                        ("ETag", etag),
                    ],
                )?;
                stream.write_all(&body[start..])
            }
            _ => reply(&mut stream, "200 OK", &[("ETag", etag)], body),
        },
    }
}

/// Read the request line and the headers.
fn read_head(stream: &mut TcpStream) -> io::Result<String> {
    let mut head = Vec::new();
    let mut buf = [0u8; 1024];
    while !head.windows(4).any(|w| w == b"\r\n\r\n") {
        let n = stream.read(&mut buf)?;
        if n == 0 || head.len() > 64 * 1024 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        head.extend_from_slice(&buf[..n]);
    }
    Ok(String::from_utf8_lossy(&head).into_owned())
}

fn write_head(stream: &mut TcpStream, status: &str, headers: &[(&str, &str)]) -> io::Result<()> {
    let mut head = format!("HTTP/1.1 {status}\r\nConnection: close\r\n");
    for (name, value) in headers {
        let _ = write!(head, "{name}: {value}\r\n");
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes())
}

fn reply(
    stream: &mut TcpStream,
    status: &str,
    headers: &[(&str, &str)],
    body: &[u8],
) -> io::Result<()> {
    let len = body.len().to_string();
    let mut all = vec![("Content-Length", len.as_str())];
    all.extend_from_slice(headers);
    write_head(stream, status, &all)?;
    stream.write_all(body)
}

/// The catalogue of the server at `port`. The workers make the same
/// archives, so they get the same hashes without a request.
pub(super) fn catalogue(port: u16) -> Catalogue {
    let releases = VERSIONS
        .iter()
        .map(|version| {
            let bytes = archive(version);
            Release {
                tag: format!("v{version}"),
                version: (*version).to_owned(),
                channel: Channel::Stable,
                created_at: 0,
                assets: vec![Asset {
                    platform: Platform::Linux,
                    size: bytes.len() as u64,
                    sha256: Some(Sha256::of(&bytes).0),
                    computed: false,
                    unpacked: None,
                }],
            }
        })
        .collect();
    Catalogue {
        generated_at: 0,
        index_etag: None,
        origins: vec![Origin {
            name: "leanprover/lean4".into(),
            url_template: format!(
                "http://127.0.0.1:{port}/{{tag}}/lean-{{version}}-{{platform}}.tar.zst"
            ),
            releases,
        }],
    }
}

/// The `.tar.zst` archive of a toolchain. A third of the library files
/// differ between the versions. The others are the same.
pub(super) fn archive(version: &str) -> Vec<u8> {
    let top = format!("lean-{version}-linux");
    let mut tar = Tar::default();
    tar.dir(&format!("{top}/"));
    tar.dir(&format!("{top}/bin/"));
    tar.file(
        &format!("{top}/bin/lean"),
        format!("#!/bin/sh\necho lean {version}\n").as_bytes(),
        true,
    );
    tar.dir(&format!("{top}/lib/"));
    // Random bytes: an archive that compresses too well is more than the
    // extract limit of 16 times the archive size.
    let own = version
        .bytes()
        .fold(0u64, |h, b| h.wrapping_mul(31).wrapping_add(u64::from(b)));
    for i in 0..LIBRARY_FILES {
        let tag = if i.is_multiple_of(3) { own } else { 0 };
        let mut rng = Rng::new((u64::from(i) << 32) ^ tag);
        let len = 256 + rng.below(6000);
        let content: Vec<u8> = (0..len).map(|_| rng.next().to_le_bytes()[0]).collect();
        tar.file(&format!("{top}/lib/F{i}.olean"), &content, false);
    }
    zstd::encode_all(&tar.finish()[..], 3).expect("zstd compresses a buffer")
}

/// A small writer of ustar archives.
#[derive(Debug, Default)]
struct Tar {
    out: Vec<u8>,
}

impl Tar {
    fn dir(&mut self, name: &str) {
        self.entry(name, 0o755, b'5', &[]);
    }

    fn file(&mut self, name: &str, data: &[u8], exec: bool) {
        self.entry(name, if exec { 0o755 } else { 0o644 }, b'0', data);
    }

    fn entry(&mut self, name: &str, mode: u32, kind: u8, data: &[u8]) {
        let mut header = [0u8; 512];
        header[..name.len()].copy_from_slice(name.as_bytes());
        octal(&mut header[100..108], u64::from(mode));
        octal(&mut header[108..116], 0);
        octal(&mut header[116..124], 0);
        octal(&mut header[124..136], data.len() as u64);
        octal(&mut header[136..148], 0);
        header[156] = kind;
        header[257..263].copy_from_slice(b"ustar\0");
        header[263..265].copy_from_slice(b"00");
        header[265..269].copy_from_slice(b"root");
        header[297..301].copy_from_slice(b"root");
        header[148..156].fill(b' ');
        let sum: u32 = header.iter().map(|&b| u32::from(b)).sum();
        header[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
        self.out.extend_from_slice(&header);
        self.out.extend_from_slice(data);
        let pad = (512 - data.len() % 512) % 512;
        self.out.resize(self.out.len() + pad, 0);
    }

    fn finish(mut self) -> Vec<u8> {
        self.out.resize(self.out.len() + 1024, 0);
        self.out
    }
}

/// Write `value` as octal digits with a trailing NUL into `field`.
fn octal(field: &mut [u8], value: u64) {
    let width = field.len() - 1;
    let text = format!("{value:0width$o}");
    field[..width].copy_from_slice(text.as_bytes());
    field[width] = 0;
}
