//! Install, list and uninstall with a local server and a small catalogue.

#[path = "../../zan-fetch/tests/common/mod.rs"]
mod common;
#[path = "../../zan-http/tests/common/server.rs"]
mod server;

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, SystemTime};

use common::{Tar, zstd};
use server::{Reply, Server};
use zan_catalogue::{Asset, Catalogue, Origin, Platform, Release, Unpacked};
use zan_errors::Code;
use zan_fetch::Sha256;
use zan_http::{Client, Config};
use zan_store::{PruneOptions, Store};
use zan_toolchain::{Dirs, Error, Event, Outcome, Source};
use zan_version::Channel;

fn client() -> Client {
    Client::new(Config {
        allow_http: true,
        backoff_base: Duration::from_millis(1),
        backoff_max: Duration::from_millis(5),
        ..Config::default()
    })
    .unwrap()
}

/// The source file of Lean in each release.
const SOURCE: &[u8] = b"prelude";

fn archive(version: &str) -> Vec<u8> {
    let top = format!("lean-{version}-linux");
    let tar = Tar::new()
        .dir(&format!("{top}/"))
        .dir(&format!("{top}/bin/"))
        .exe(&format!("{top}/bin/lean"), b"#!/bin/sh\necho lean\n")
        .dir(&format!("{top}/lib/"))
        .file(&format!("{top}/lib/Init.olean"), version.as_bytes())
        .file(
            &format!("{top}/lib/libshared.a"),
            b"the same in each release",
        )
        .dir(&format!("{top}/src/"))
        .file(&format!("{top}/src/Init.lean"), SOURCE)
        .finish();
    zstd(&tar)
}

/// A catalogue with v4.0.0 and v4.1.0 for Linux at a local server.
fn catalogue(server: &Server, archives: &[(&str, &[u8])], unpacked: Option<Unpacked>) -> Catalogue {
    let releases = archives
        .iter()
        .map(|(version, bytes)| Release {
            tag: format!("v{version}"),
            version: (*version).to_owned(),
            channel: Channel::Stable,
            created_at: 0,
            assets: vec![Asset {
                platform: Platform::Linux,
                size: bytes.len() as u64,
                sha256: Some(Sha256::of(bytes).0),
                computed: false,
                unpacked,
            }],
        })
        .collect();
    Catalogue {
        generated_at: 0,
        index_etag: None,
        origins: vec![Origin {
            name: "leanprover/lean4".into(),
            url_template: server.url("/{tag}/lean-{version}-{platform}.tar.zst"),
            releases,
        }],
    }
}

fn serve(archives: Vec<(String, Vec<u8>)>) -> Server {
    Server::start(move |_, request| {
        archives
            .iter()
            .find(|(path, _)| *path == request.path)
            .map_or_else(
                || Reply::status(404),
                |(_, bytes)| Reply::file(bytes, None, request),
            )
    })
}

struct Setup {
    _dir: tempfile::TempDir,
    dirs: Dirs,
    store: Store,
}

fn setup() -> Setup {
    let dir = tempfile::tempdir().unwrap();
    let dirs = Dirs {
        cache: dir.path().join("cache"),
        config: dir.path().join("config"),
        elan_home: Some(dir.path().join("elan")),
    };
    let store = Store::open(&dirs.cache).unwrap();
    Setup {
        _dir: dir,
        dirs,
        store,
    }
}

fn cwd() -> &'static Path {
    Path::new("/nonexistent-zan-test-dir")
}

fn entries(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

/// Each file of an installed toolchain is read-only, so that an editor does
/// not change the source of Lean.
fn assert_read_only(toolchain: &Path) {
    for file in [
        "bin/lean",
        "lib/Init.olean",
        "lib/libshared.a",
        "src/Init.lean",
    ] {
        let path = toolchain.join(file);
        assert!(
            fs::metadata(&path).unwrap().permissions().readonly(),
            "{} is not read-only",
            path.display()
        );
    }
}

#[test]
#[allow(clippy::too_many_lines, reason = "one story from install to uninstall")]
fn install_list_uninstall() {
    let (a, b) = (archive("4.0.0"), archive("4.1.0"));
    let server = serve(vec![
        ("/v4.0.0/lean-4.0.0-linux.tar.zst".into(), a.clone()),
        ("/v4.1.0/lean-4.1.0-linux.tar.zst".into(), b.clone()),
    ]);
    let catalogue = catalogue(&server, &[("4.0.0", &a), ("4.1.0", &b)], None);
    let s = setup();
    let client = client();

    let target = zan_toolchain::resolve("4.0.0", cwd(), &catalogue, Platform::Linux).unwrap();
    let mut events = Vec::new();
    let outcome =
        zan_toolchain::install(&s.store, &client, &target, &mut |e| events.push(e)).unwrap();
    let Outcome::Installed(first) = outcome else {
        panic!("not installed: {outcome:?}");
    };
    assert_eq!(
        first.path,
        s.dirs.toolchains().join("leanprover--lean4---v4.0.0")
    );
    assert_eq!(first.receipt.name, "leanprover/lean4:v4.0.0");
    assert_eq!(first.receipt.files, 4);
    assert_eq!(first.shared_bytes, 0);
    assert_eq!(first.download_size, a.len() as u64);
    assert_eq!(events.first(), Some(&Event::Downloading));
    assert_eq!(events.last(), Some(&Event::Storing));
    assert!(
        events
            .iter()
            .any(|e| matches!(e, Event::Progress(p) if p.done))
    );
    assert_eq!(
        fs::read(first.path.join("lib/Init.olean")).unwrap(),
        b"4.0.0"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(first.path.join("bin/lean"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o555);
    }
    assert_read_only(&first.path);
    assert!(s.store.has_tree(&first.receipt.tree));

    // A second install does nothing.
    let again = zan_toolchain::install(&s.store, &client, &target, &mut |_| {}).unwrap();
    assert_eq!(again, Outcome::Present(first.path.clone()));
    assert_eq!(server.requests().len(), 1);

    // The second release shares all files but lib/Init.olean with the first.
    let target = zan_toolchain::resolve(
        "leanprover/lean4:v4.1.0",
        cwd(),
        &catalogue,
        Platform::Linux,
    )
    .unwrap();
    let Outcome::Installed(second) =
        zan_toolchain::install(&s.store, &client, &target, &mut |_| {}).unwrap()
    else {
        panic!("not installed");
    };
    assert_eq!(
        second.shared_bytes,
        (b"#!/bin/sh\necho lean\n".len() + b"the same in each release".len() + SOURCE.len()) as u64
    );

    // A file that is a link to an object of the first release is read-only too.
    assert_read_only(&second.path);

    // elan has v4.1.0 and v4.2.0. The list has zan's v4.1.0 and elan's v4.2.0.
    for version in ["4.1.0", "4.2.0"] {
        let bin = s
            .dirs
            .elan_toolchains()
            .unwrap()
            .join(format!("leanprover--lean4---v{version}/bin"));
        fs::create_dir_all(&bin).unwrap();
        fs::write(
            bin.join(if cfg!(windows) { "lean.exe" } else { "lean" }),
            "",
        )
        .unwrap();
    }
    let list = zan_toolchain::installed(&s.dirs).unwrap();
    let names: Vec<(&str, Source)> = list.iter().map(|t| (t.name.as_str(), t.source)).collect();
    assert_eq!(
        names,
        [
            ("leanprover/lean4:v4.2.0", Source::Elan),
            ("leanprover/lean4:v4.1.0", Source::Zan),
            ("leanprover/lean4:v4.0.0", Source::Zan),
        ]
    );
    assert_eq!(list[2].receipt.as_ref(), Some(&first.receipt));

    // Uninstall. The prune after it sees the data from before `between` as
    // old.
    std::thread::sleep(Duration::from_millis(100));
    let between = SystemTime::now();
    std::thread::sleep(Duration::from_millis(100));
    let name = zan_toolchain::canonical("v4.0.0", cwd(), &catalogue).unwrap();
    let removed = zan_toolchain::uninstall(&s.store, &s.dirs, &name).unwrap();
    assert_eq!(removed.path, first.path);
    assert_eq!(removed.receipt, Some(first.receipt.clone()));
    assert!(!first.path.exists());
    // The objects stay for the other toolchain and for garbage collection.
    assert!(s.store.has_tree(&first.receipt.tree));
    let err = zan_toolchain::uninstall(&s.store, &s.dirs, &name).unwrap_err();
    assert!(matches!(err, Error::NotInstalled { elan: None, .. }));
    assert_eq!(err.code(), Code::UnknownToolchain);

    // zan does not remove the toolchains of elan.
    let name = zan_toolchain::canonical("v4.2.0", cwd(), &catalogue).unwrap();
    let err = zan_toolchain::uninstall(&s.store, &s.dirs, &name).unwrap_err();
    assert!(matches!(err, Error::NotInstalled { elan: Some(_), .. }));
    let diagnostic = err.to_diagnostic();
    assert!(
        diagnostic
            .hints()
            .iter()
            .any(|h| h.contains("elan toolchain uninstall")),
        "{diagnostic:?}"
    );

    // Only the toolchain of v4.1.0, its usage stamp and the lock files are
    // left.
    let left: Vec<String> = entries(&s.dirs.toolchains());
    assert_eq!(
        left,
        [
            "leanprover--lean4---v4.0.0.lock",
            "leanprover--lean4---v4.1.0",
            "leanprover--lean4---v4.1.0.lock",
            "leanprover--lean4---v4.1.0.used",
        ]
    );

    // A prune after the uninstall frees the objects that only v4.0.0 used,
    // and the trash of the uninstall.
    let lock = s.store.lock(|_| {}).unwrap();
    let mut options = PruneOptions::new(vec![second.receipt.tree]);
    options.grace = Duration::ZERO;
    options.now = between;
    let pruned = s.store.prune(&lock, &options).unwrap();
    assert_eq!((pruned.objects, pruned.trees), (1, 1), "{pruned:?}");
    assert!(
        !s.store
            .has_object(&zan_store::ObjectId::of(b"4.0.0"), false)
    );
    assert!(s.store.has_tree(&second.receipt.tree));
    assert_eq!(entries(s.store.tmp()), Vec::<String>::new());

    // The uninstalled toolchain installs again in the same place.
    let target = zan_toolchain::resolve("4.0.0", cwd(), &catalogue, Platform::Linux).unwrap();
    let outcome = zan_toolchain::install(&s.store, &client, &target, &mut |_| {}).unwrap();
    assert!(matches!(&outcome, Outcome::Installed(t) if t.path == first.path));
    assert_read_only(&first.path);
}

fn assert_nothing_installed(s: &Setup) {
    let left: Vec<PathBuf> = fs::read_dir(s.dirs.toolchains())
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_none_or(|e| e != "lock"))
        .collect();
    assert_eq!(left, Vec::<PathBuf>::new());
    assert_eq!(entries(s.store.tmp()), Vec::<String>::new());
}

#[test]
fn wrong_tree_installs_nothing() {
    let a = archive("4.0.0");
    let server = serve(vec![("/v4.0.0/lean-4.0.0-linux.tar.zst".into(), a.clone())]);
    let unpacked = Unpacked {
        size: 5 + 24 + 20 + 7,
        entries: 7,
        tree: [9; 32],
    };
    let catalogue = catalogue(&server, &[("4.0.0", &a)], Some(unpacked));
    let s = setup();
    let target = zan_toolchain::resolve("v4.0.0", cwd(), &catalogue, Platform::Linux).unwrap();
    let err = zan_toolchain::install(&s.store, &client(), &target, &mut |_| {}).unwrap_err();
    assert!(matches!(err, Error::TreeMismatch { .. }), "{err:?}");
    assert_eq!(err.code(), Code::VerifyFailed);
    assert_nothing_installed(&s);
}

#[test]
fn wrong_checksum_installs_nothing() {
    let a = archive("4.0.0");
    let server = serve(vec![("/v4.0.0/lean-4.0.0-linux.tar.zst".into(), a.clone())]);
    let mut catalogue = catalogue(&server, &[("4.0.0", &a)], None);
    catalogue.origins[0].releases[0].assets[0].sha256 = Some([0; 32]);
    let s = setup();
    let target = zan_toolchain::resolve("v4.0.0", cwd(), &catalogue, Platform::Linux).unwrap();
    let err = zan_toolchain::install(&s.store, &client(), &target, &mut |_| {}).unwrap_err();
    assert_eq!(err.code(), Code::ChecksumMismatch, "{err:?}");
    // zan downloads a second time before it gives up.
    assert_eq!(server.requests().len(), 2);
    assert_nothing_installed(&s);
}

/// The archive comes from the mirror only, and the catalogue has its
/// SHA-256.
#[test]
fn a_mirror_serves_the_archive_and_the_catalogue_checks_it() {
    let good = archive("4.0.0");
    let mut bad = good.clone();
    let middle = bad.len() / 2;
    bad[middle] ^= 1;
    let path = "/m/leanprover/lean4/v4.0.0/lean-4.0.0-linux.tar.zst";
    let server_with = |bytes: &[u8]| serve(vec![(path.to_owned(), bytes.to_vec())]);
    let install = |server: &Server| {
        let mut catalogue = catalogue(server, &[("4.0.0", &good)], None);
        catalogue.origins[0].url_template =
            "https://up.invalid/lean4/{tag}/lean-{version}-{platform}.tar.zst".into();
        let mut config = client().config().clone();
        config
            .mirrors
            .add(
                "https://up.invalid/lean4",
                &server.url("/m/leanprover/lean4"),
            )
            .unwrap();
        let client = Client::new(config).unwrap();
        let s = setup();
        let target = zan_toolchain::resolve("4.0.0", cwd(), &catalogue, Platform::Linux).unwrap();
        zan_toolchain::install(&s.store, &client, &target, &mut |_| {})
    };

    let server = server_with(&good);
    assert!(matches!(install(&server), Ok(Outcome::Installed(_))));
    assert_eq!(server.requests().len(), 1);

    let e = install(&server_with(&bad)).unwrap_err();
    // The unpack can fail before zan has the SHA-256 of the whole file.
    let refused = [Code::ChecksumMismatch, Code::VerifyFailed];
    assert!(refused.contains(&e.code()), "{e:?}");

    let server = serve(Vec::new());
    let e = install(&server).unwrap_err().to_diagnostic();
    let text = format!("{e:?}");
    assert!(
        text.contains(&server.url("/m/leanprover/lean4/v4.0.0")),
        "{text}"
    );
    assert!(
        text.contains("a mirror of https://up.invalid/lean4"),
        "{text}"
    );
    assert!(e.hints().iter().any(|h| h.contains("mirror")), "{text}");
}

/// When the first server gives no answer, zan gets the same archive from the
/// second one. With a mirror, zan asks only the mirror.
#[test]
fn a_second_server_helps_in_an_outage() {
    let a = archive("4.0.0");
    let down = Server::start(|_, _| Reply::status(502));
    let up = serve(vec![("/v4.0.0/lean.tar.zst".into(), a.clone())]);
    let catalogue = catalogue(&down, &[("4.0.0", &a)], None);
    let mut target = zan_toolchain::resolve("4.0.0", cwd(), &catalogue, Platform::Linux).unwrap();
    let install = |client: &Client, target: &zan_toolchain::Target<'_>| {
        let s = setup();
        let mut events = Vec::new();
        let result = zan_toolchain::install(&s.store, client, target, &mut |e| events.push(e));
        let second = events.iter().filter(|e| **e == Event::SecondServer).count();
        (result, second)
    };

    // With no second server, the error is the one of the first.
    let (result, second) = install(&client(), &target);
    assert!(result.unwrap_err().to_string().contains("HTTP 502"));
    assert_eq!(second, 0);

    target.second_url = Some(up.url("/v4.0.0/lean.tar.zst"));
    let (result, second) = install(&client(), &target);
    assert!(matches!(result, Ok(Outcome::Installed(_))), "{result:?}");
    assert_eq!((second, up.requests().len()), (1, 1));

    // Neither has the file.
    target.second_url = Some(up.url("/none"));
    let (result, second) = install(&client(), &target);
    assert!(result.unwrap_err().to_string().contains(&target.url));
    assert_eq!((second, up.requests().len()), (1, 2));

    // The mirror is the only server.
    let mut config = client().config().clone();
    let upstream = "https://up.invalid/lean4";
    config.mirrors.add(upstream, &down.url("/m")).unwrap();
    target.url = format!("{upstream}/v4.0.0/lean.tar.zst");
    let (result, second) = install(&Client::new(config).unwrap(), &target);
    assert!(result.unwrap_err().to_string().contains("HTTP 502"));
    assert_eq!((second, up.requests().len()), (0, 2));
}

/// A computer with no network installs from the archive in a bundle. The
/// checks are the ones of a download.
#[test]
fn an_archive_in_a_file() {
    let a = archive("4.0.0");
    let server = serve(Vec::new());
    let catalogue = catalogue(&server, &[("4.0.0", &a)], None);
    let s = setup();
    let target = zan_toolchain::resolve("4.0.0", cwd(), &catalogue, Platform::Linux).unwrap();
    let file = s.dirs.cache.join("the archive");
    let install = |bytes: &[u8]| {
        fs::write(&file, bytes).unwrap();
        zan_toolchain::install_file(&s.store, &file, &target, &mut |e| {
            assert_eq!(e, Event::Storing);
        })
    };
    let mut other = a.clone();
    *other.last_mut().unwrap() ^= 1;
    for bad in [&other[..], &a[..a.len() - 1], &[&a[..], b"x"].concat(), b""] {
        install(bad).unwrap_err();
        assert_nothing_installed(&s);
    }

    let Outcome::Installed(done) = install(&a).unwrap() else {
        panic!("not installed");
    };
    assert_eq!(
        fs::read(done.path.join("lib/Init.olean")).unwrap(),
        b"4.0.0"
    );
    assert_read_only(&done.path);
    assert_eq!(install(b"").unwrap(), Outcome::Present(done.path.clone()));

    // An editor changed a file and its object, so the repair reads the
    // archive again.
    let source = done.path.join("src/Init.lean");
    overwrite(&source);
    install(b"").unwrap_err();
    assert_eq!(
        install(&a).unwrap(),
        Outcome::Repaired {
            path: done.path,
            files: vec![source.clone()],
        }
    );
    assert_eq!(fs::read(&source).unwrap(), SOURCE);
    assert_eq!(server.requests().len(), 0);
}

/// VS Code changes a read-only file when the user selects "Overwrite": it
/// makes the file writable and writes into it. The file is a hard link, so
/// each toolchain with the same file changes.
#[expect(
    clippy::permissions_set_readonly_false,
    reason = "the test changes the file as VS Code does"
)]
fn overwrite(path: &Path) {
    let mut permissions = fs::metadata(path).unwrap().permissions();
    permissions.set_readonly(false);
    fs::set_permissions(path, permissions).unwrap();
    fs::write(path, b"changed").unwrap();
}

#[test]
fn an_install_puts_a_changed_source_file_back() {
    let (a, b) = (archive("4.0.0"), archive("4.1.0"));
    let server = serve(vec![
        ("/v4.0.0/lean-4.0.0-linux.tar.zst".into(), a.clone()),
        ("/v4.1.0/lean-4.1.0-linux.tar.zst".into(), b.clone()),
    ]);
    let catalogue = catalogue(&server, &[("4.0.0", &a), ("4.1.0", &b)], None);
    let s = setup();
    let client = client();
    let install = |version: &str| {
        let target = zan_toolchain::resolve(version, cwd(), &catalogue, Platform::Linux).unwrap();
        zan_toolchain::install(&s.store, &client, &target, &mut |_| {}).unwrap()
    };
    let changed = |toolchain: &Path| -> Vec<PathBuf> {
        let receipt = zan_toolchain::Receipt::read(toolchain).unwrap().unwrap();
        let tree = s.store.tree(&receipt.tree).unwrap();
        zan_toolchain::changed_sources(toolchain, &tree)
            .into_iter()
            .map(|file| file.path)
            .collect()
    };
    let paths = ["4.0.0", "4.1.0"].map(|version| match install(version) {
        Outcome::Installed(done) => done.path,
        other => panic!("not installed: {other:?}"),
    });
    let sources = paths.clone().map(|path| path.join("src/Init.lean"));
    assert_eq!(changed(&paths[0]), Vec::<PathBuf>::new());

    overwrite(&sources[0]);
    for (path, source) in paths.iter().zip(&sources) {
        // First the check: a read updates the directory entry on NTFS.
        assert_eq!(changed(path), std::slice::from_ref(source));
        assert_eq!(fs::read(source).unwrap(), b"changed");
    }

    // The object is damaged, so the first repair downloads the archive.
    assert_eq!(
        install("4.0.0"),
        Outcome::Repaired {
            path: paths[0].clone(),
            files: vec![sources[0].clone()],
        }
    );
    assert_eq!(server.requests().len(), 3);
    assert_eq!(fs::read(&sources[0]).unwrap(), SOURCE);
    assert_eq!(changed(&paths[0]), Vec::<PathBuf>::new());
    assert_eq!(changed(&paths[1]), std::slice::from_ref(&sources[1]));

    // The second repair takes the file from the store.
    assert!(matches!(install("4.1.0"), Outcome::Repaired { .. }));
    assert_eq!(server.requests().len(), 3);
    for (path, source) in paths.iter().zip(&sources) {
        assert_eq!(fs::read(source).unwrap(), SOURCE);
        assert_eq!(changed(path), Vec::<PathBuf>::new());
        assert_read_only(path);
    }
    assert_eq!(entries(s.store.tmp()), Vec::<String>::new());
    assert_eq!(install("4.0.0"), Outcome::Present(paths[0].clone()));

    // An editor that puts the mode back is found by the time of the file.
    overwrite(&sources[1]);
    let mut permissions = fs::metadata(&sources[1]).unwrap().permissions();
    permissions.set_readonly(true);
    fs::set_permissions(&sources[1], permissions).unwrap();
    assert_eq!(changed(&paths[1]), std::slice::from_ref(&sources[1]));
}

/// An archive of v4.0.0 that the client reads in more than one part.
fn large_archive() -> Vec<u8> {
    let top = "lean-4.0.0-linux";
    let tar = Tar::new()
        .dir(&format!("{top}/"))
        .dir(&format!("{top}/bin/"))
        .exe(&format!("{top}/bin/lean"), b"#!/bin/sh\necho lean\n")
        .file(&format!("{top}/lib.bin"), &server::noise(256 * 1024, 7))
        .finish();
    zstd(&tar)
}

/// The target v4.0.0 of a catalogue at `server`, which serves `archive`.
fn large_target(archive: &[u8]) -> (Server, Catalogue) {
    let server = serve(vec![(
        "/v4.0.0/lean-4.0.0-linux.tar.zst".into(),
        archive.to_vec(),
    )]);
    let catalogue = catalogue(&server, &[("4.0.0", archive)], None);
    (server, catalogue)
}

/// Whether a process can take the lock of the toolchain now.
fn lock_is_free(s: &Setup, dir: &str) -> bool {
    let path = s.dirs.toolchains().join(format!("{dir}.lock"));
    zan_fs::LockOptions::exclusive().try_lock(&path).is_ok()
}

// A stop in the middle of the download installs nothing, deletes the
// staging directory and frees the lock.
#[test]
fn a_stop_in_the_download_installs_nothing() {
    let archive = large_archive();
    let (server, catalogue) = large_target(&archive);
    let s = setup();
    let target = zan_toolchain::resolve("4.0.0", cwd(), &catalogue, Platform::Linux).unwrap();
    let stop = AtomicBool::new(false);
    let err = zan_toolchain::install_until(&s.store, &client(), &target, &stop, &mut |event| {
        if matches!(event, Event::Progress(_)) {
            stop.store(true, Ordering::Release);
        }
    })
    .unwrap_err();
    assert!(
        matches!(&err, Error::Stopped(name) if name == "leanprover/lean4:v4.0.0"),
        "{err:?}"
    );
    // A stop is not a damaged download, so zan does not download again.
    assert_eq!(server.requests().len(), 1);
    assert_nothing_installed(&s);
    assert!(lock_is_free(&s, &target.dir_name()));
}

// When another process installs the toolchain, a stop ends the wait for
// its lock. The other process keeps the lock.
#[test]
fn a_stop_ends_the_wait_for_another_install() {
    let archive = large_archive();
    let (server, catalogue) = large_target(&archive);
    let s = setup();
    let target = zan_toolchain::resolve("4.0.0", cwd(), &catalogue, Platform::Linux).unwrap();
    fs::create_dir_all(s.dirs.toolchains()).unwrap();
    let path = s
        .dirs
        .toolchains()
        .join(format!("{}.lock", target.dir_name()));
    let _other = zan_fs::LockOptions::exclusive().try_lock(&path).unwrap();
    let stop = AtomicBool::new(false);
    let mut waited = false;
    let err = zan_toolchain::install_until(&s.store, &client(), &target, &stop, &mut |event| {
        if matches!(event, Event::Waiting { .. }) {
            waited = true;
            stop.store(true, Ordering::Release);
        }
    })
    .unwrap_err();
    assert!(waited);
    assert!(matches!(err, Error::Stopped(_)), "{err:?}");
    assert_eq!(server.requests().len(), 0);
    assert!(!lock_is_free(&s, &target.dir_name()));
    assert!(!s.dirs.toolchains().join(target.dir_name()).exists());
}

// A process that waits for the lock is not broken by a stop of the
// install that holds the lock: it gets the lock and installs the
// toolchain itself.
#[test]
fn after_a_stop_the_waiting_install_installs() {
    let archive = large_archive();
    let (server, catalogue) = large_target(&archive);
    let s = setup();
    let client = client();
    let target = zan_toolchain::resolve("4.0.0", cwd(), &catalogue, Platform::Linux).unwrap();
    let (downloads, downloading) = mpsc::channel::<()>();
    let (waits, waiting) = mpsc::channel::<()>();
    let stop = AtomicBool::new(false);
    let (store, client, target, stop) = (&s.store, &client, &target, &stop);
    let (first, second) = thread::scope(|scope| {
        let first = scope.spawn(move || {
            zan_toolchain::install_until(store, client, target, stop, &mut |event| {
                if matches!(event, Event::Progress(_)) && !stop.load(Ordering::Acquire) {
                    downloads.send(()).unwrap();
                    waiting.recv().unwrap();
                    stop.store(true, Ordering::Release);
                }
            })
        });
        downloading.recv().unwrap();
        let second = scope.spawn(move || {
            zan_toolchain::install(store, client, target, &mut |event| {
                if matches!(event, Event::Waiting { .. }) {
                    waits.send(()).unwrap();
                }
            })
        });
        (first.join().unwrap(), second.join().unwrap())
    });
    assert!(matches!(first, Err(Error::Stopped(_))), "{first:?}");
    let Ok(Outcome::Installed(done)) = second else {
        panic!("{second:?}");
    };
    assert!(done.path.join("bin/lean").is_file());
    assert_eq!(server.requests().len(), 2);
    assert_eq!(entries(s.store.tmp()), Vec::<String>::new());
    assert!(lock_is_free(&s, &target.dir_name()));
}

/// An archive of v4.0.0 with about 40 MB in 300 files, so that all threads
/// of an install have work at the same time.
fn busy_archive() -> Vec<u8> {
    let top = "lean-4.0.0-linux";
    let mut tar = Tar::new().dir(&format!("{top}/"));
    for i in 0..300 {
        let data = server::noise([0, 5_000, 400_000][i % 3], i as u64);
        tar = tar.file(&format!("{top}/lib/f{i}"), &data);
    }
    zstd(&tar.finish())
}

/// Run `test` on another thread, and fail if it does not end.
fn in_time(test: impl FnOnce() + Send + 'static) {
    let (ends, end) = mpsc::channel();
    let thread = thread::spawn(move || {
        test();
        let _ = ends.send(());
    });
    let result = end.recv_timeout(Duration::from_secs(120));
    assert_ne!(
        result,
        Err(mpsc::RecvTimeoutError::Timeout),
        "the install hangs"
    );
    thread.join().unwrap();
}

/// Install v4.0.0 from a server that sends `archive`. The catalogue has the
/// size and the SHA-256 of `listed`. Nothing may be left of the install.
fn refused(archive: &[u8], listed: &[u8]) -> Error {
    let (server, _) = large_target(archive);
    let catalogue = catalogue(&server, &[("4.0.0", listed)], None);
    let s = setup();
    let target = zan_toolchain::resolve("4.0.0", cwd(), &catalogue, Platform::Linux).unwrap();
    let err = zan_toolchain::install(&s.store, &client(), &target, &mut |_| {}).unwrap_err();
    assert_nothing_installed(&s);
    assert!(lock_is_free(&s, &target.dir_name()));
    err
}

// All files are on the disk when zan sees that the hash is wrong. The
// change is in a frame that a decoder skips, so only the hash shows it.
#[test]
fn a_wrong_hash_at_the_end_installs_nothing() {
    in_time(|| {
        let mut listed = busy_archive();
        listed.extend([0x50, 0x2a, 0x4d, 0x18, 1, 0, 0, 0, 7]);
        let mut sent = listed.clone();
        *sent.last_mut().unwrap() = 8;
        let err = refused(&sent, &listed);
        assert_eq!(err.code(), Code::ChecksumMismatch, "{err:?}");
    });
}

// The decoder fails in the middle, while the download and the writers run.
#[test]
fn a_broken_archive_installs_nothing() {
    in_time(|| {
        let listed = busy_archive();
        let mut sent = listed.clone();
        let middle = sent.len() / 2;
        sent[middle..middle + 200_000].fill(0xff);
        let err = refused(&sent, &listed);
        assert_eq!(err.code(), Code::VerifyFailed, "{err:?}");
    });
}

// A stop while the threads download, decode and write ends all of them.
#[test]
fn a_stop_while_all_threads_work_installs_nothing() {
    in_time(|| {
        let archive = busy_archive();
        let (server, catalogue) = large_target(&archive);
        let target = zan_toolchain::resolve("4.0.0", cwd(), &catalogue, Platform::Linux).unwrap();
        for part in 1..10 {
            let s = setup();
            let stop = AtomicBool::new(false);
            let at = archive.len() as u64 * part / 10;
            let err =
                zan_toolchain::install_until(&s.store, &client(), &target, &stop, &mut |event| {
                    if matches!(event, Event::Progress(p) if p.received >= at) {
                        stop.store(true, Ordering::Release);
                    }
                })
                .unwrap_err();
            assert!(matches!(err, Error::Stopped(_)), "{err:?}");
            assert_nothing_installed(&s);
            assert!(lock_is_free(&s, &target.dir_name()));
        }
        assert_eq!(server.requests().len(), 9);
    });
}
