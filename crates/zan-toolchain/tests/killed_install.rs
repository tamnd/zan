//! Kill an install at different times, and check that it leaves no
//! toolchain and no bad object, and that the next install is complete.

#[path = "../../zan-fetch/tests/common/mod.rs"]
mod common;
#[path = "../../zan-http/tests/common/server.rs"]
mod server;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use common::{Tar, zstd};
use server::{Reply, Server, noise};
use zan_catalogue::{Asset, Catalogue, Origin, Platform, Release};
use zan_fetch::Sha256;
use zan_http::{Client, Config};
use zan_store::{Error, Store, Tree};
use zan_toolchain::{Dirs, Outcome, Receipt};
use zan_version::Channel;

/// The directory of the store, for the child.
const CHILD_DIR: &str = "ZAN_TEST_INSTALL_DIR";
/// The URL of the server of the parent, for the child.
const CHILD_URL: &str = "ZAN_TEST_INSTALL_URL";
/// Set when the child syncs its files.
const CHILD_SYNC: &str = "ZAN_TEST_INSTALL_SYNC";

const ROUNDS: u32 = 16;

const FILES: u32 = 240;

/// The data of all files. The sizes go from 0 to 2 MiB, on both sides of
/// the size of a buffer.
static DATA: LazyLock<Vec<Vec<u8>>> = LazyLock::new(|| {
    let len = |i| match i % 40 {
        0 => 2 << 20,
        1 => 256 << 10,
        2 => (256 << 10) + 1,
        n => (n as usize - 3) * 1000,
    };
    (0..FILES).map(|i| noise(len(i), u64::from(i))).collect()
});

fn data(i: u32) -> &'static [u8] {
    &DATA[i as usize]
}

fn name(i: u32) -> String {
    format!("lib/d{}/f{i}.olean", i % 7)
}

fn archive() -> Vec<u8> {
    let mut tar = Tar::new().dir("lean-4.0.0-linux/");
    for i in 0..FILES {
        tar = tar.file(&format!("lean-4.0.0-linux/{}", name(i)), data(i));
    }
    zstd(&tar.finish())
}

fn dirs(root: &Path) -> Dirs {
    Dirs {
        cache: root.join("cache"),
        config: root.join("config"),
        elan_home: None,
    }
}

/// Install v4.0.0 from the server at `url` into the store in `root`.
fn install(root: &Path, url: &str, archive: &[u8], sync: bool) -> Outcome {
    let catalogue = Catalogue {
        generated_at: 0,
        index_etag: None,
        origins: vec![Origin {
            name: "leanprover/lean4".into(),
            url_template: url.to_owned(),
            releases: vec![Release {
                tag: "v4.0.0".into(),
                version: "4.0.0".into(),
                channel: Channel::Stable,
                created_at: 0,
                assets: vec![Asset {
                    platform: Platform::Linux,
                    size: archive.len() as u64,
                    sha256: Some(Sha256::of(archive).0),
                    computed: false,
                    unpacked: None,
                }],
            }],
        }],
    };
    let client = Client::new(Config {
        allow_http: true,
        ..Config::default()
    })
    .unwrap();
    let store = Store::open(&dirs(root).cache).unwrap().sync(sync);
    let target = zan_toolchain::resolve("4.0.0", root, &catalogue, Platform::Linux).unwrap();
    zan_toolchain::install(&store, &client, &target, &mut |_| {}).unwrap()
}

/// The install of the child. Without its variables, this test does nothing.
#[test]
fn child() {
    let Some(root) = std::env::var_os(CHILD_DIR).map(PathBuf::from) else {
        return;
    };
    let url = std::env::var(CHILD_URL).unwrap();
    let archive = fs::read(root.join("archive")).unwrap();
    install(
        &root,
        &url,
        &archive,
        std::env::var_os(CHILD_SYNC).is_some(),
    );
}

fn start(root: &Path, url: &str, sync: bool) -> Child {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args(["child", "--exact", "--test-threads=1"])
        .env(CHILD_DIR, root)
        .env(CHILD_URL, url)
        .stdin(Stdio::null())
        .stdout(Stdio::null());
    if sync {
        command.env(CHILD_SYNC, "1");
    }
    command.spawn().unwrap()
}

/// The only toolchain in the store, if there is one.
fn published(root: &Path) -> Option<PathBuf> {
    let mut all = fs::read_dir(dirs(root).toolchains())
        .ok()?
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.is_dir());
    let found = all.next();
    assert_eq!(all.next(), None);
    found
}

/// Check that each file of the toolchain in `dir` has its right content.
fn assert_complete(dir: &Path) {
    for i in 0..FILES {
        let found = fs::read(dir.join(name(i))).unwrap();
        assert!(found == data(i), "{} has other content", name(i));
    }
}

/// Check that no object of `tree` is in the store with wrong content.
/// Returns the number of objects that are there.
fn assert_no_bad_object(store: &Store, tree: &Tree) -> usize {
    let mut there = 0;
    for (id, exec) in tree.objects() {
        match store.verify_object(&id, exec) {
            Ok(()) => there += 1,
            Err(Error::Io { source, .. }) if source.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => panic!("a killed install left a bad object: {e:?}"),
        }
    }
    there
}

#[test]
#[allow(clippy::print_stdout, reason = "the result of each round")]
fn a_killed_install_leaves_nothing_usable() {
    let archive = archive();
    let body = archive.clone();
    // The pause makes sure that some kills come during the download.
    let server = Server::start(move |_, request| {
        Reply::file(&body, None, request).pause(body.len() / 2, Duration::from_millis(100))
    });
    let url = server.url("/{tag}/lean-{version}-{platform}.tar.zst");
    let fresh = || {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("archive"), &archive).unwrap();
        dir
    };
    // One install that nobody stops, for the tree and the time.
    let whole = fresh();
    let begin = Instant::now();
    assert!(start(whole.path(), &url, true).wait().unwrap().success());
    let full = begin.elapsed();
    let dir = published(whole.path()).unwrap();
    assert_complete(&dir);
    let want = Receipt::read(&dir).unwrap().unwrap();
    let tree = Store::open(&dirs(whole.path()).cache)
        .unwrap()
        .tree(&want.tree)
        .unwrap();

    let mut stopped = 0;
    for round in 0..ROUNDS {
        let root = fresh();
        let sync = round % 2 == 0;
        let mut child = start(root.path(), &url, sync);
        std::thread::sleep(full * round / ROUNDS);
        let running = child.try_wait().unwrap().is_none();
        let _ = child.kill();
        child.wait().unwrap();
        stopped += u32::from(running);

        // The kill can come after the rename, and then all is there.
        let before = published(root.path());
        if let Some(dir) = &before {
            assert_complete(dir);
        }
        let store = Store::open(&dirs(root.path()).cache).unwrap();
        let objects = assert_no_bad_object(&store, &tree);
        println!(
            "round {round}: running {running}, published {}, {objects} objects before the next install",
            before.is_some()
        );

        let outcome = install(root.path(), &url, &archive, sync);
        assert_eq!(matches!(outcome, Outcome::Present(_)), before.is_some());
        let dir = published(root.path()).unwrap();
        assert_complete(&dir);
        assert_eq!(Receipt::read(&dir).unwrap().unwrap(), want);
        assert_eq!(assert_no_bad_object(&store, &tree), tree.objects().count());
    }
    assert!(stopped > 0, "no kill came while an install ran");
}
