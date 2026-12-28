//! `zan self update` against a local server that serves fake releases.

#![cfg(unix)]

mod common;
#[path = "../../zan-http/tests/common/server.rs"]
mod server;
#[path = "common/sign.rs"]
mod sign;

use std::collections::HashMap;
use std::fs;
use std::sync::Arc;
use std::time::Duration;

use common::{Install, fake_zan, tar_gz};
use server::{Reply, Server};
use sign::Signer;
use zan_errors::Code;
use zan_fetch::Sha256;
use zan_http::{Client, Config};
use zan_self::{Error, Source, UpdateOptions, Version, same_file, update};

const TARGET: &str = match zan_self::TARGET {
    Some(target) => target,
    None => "x86_64-unknown-linux-gnu",
};

fn client() -> Client {
    Client::new(Config {
        allow_http: true,
        attempts: 1,
        backoff_base: Duration::from_millis(1),
        backoff_max: Duration::from_millis(5),
        ..Config::default()
    })
    .unwrap()
}

fn v(text: &str) -> Version {
    text.parse().unwrap()
}

/// A server with the releases `versions`. The release list is at
/// `/releases`, and the files are at `/download/v<version>/<file>`.
/// `bad_sum` gives a wrong checksum for that version.
fn serve(versions: &[&str], bad_sum: Option<&str>) -> Server {
    serve_signed(versions, bad_sum, |_, _| None)
}

/// The same with the signature that `sign` gives for a version and its
/// checksum file.
fn serve_signed(
    versions: &[&str],
    bad_sum: Option<&str>,
    sign: impl Fn(&str, &[u8]) -> Option<String>,
) -> Server {
    let asset = zan_self::archive_name(TARGET);
    let member = zan_self::binary_member(TARGET);
    let mut files: HashMap<String, Vec<u8>> = HashMap::new();
    let mut list = Vec::new();
    for version in versions {
        let archive = tar_gz(&[
            (&format!("zan-{TARGET}/"), b""),
            (&format!("zan-{TARGET}/README.md"), b"readme"),
            (&member, &fake_zan(version)),
        ]);
        let sum = if bad_sum == Some(*version) {
            Sha256::of(b"something else")
        } else {
            Sha256::of(&archive)
        };
        let sums = format!("{sum}  {asset}\n{}  zan-other.zip\n", Sha256::of(b"x"));
        if let Some(signature) = sign(version, sums.as_bytes()) {
            files.insert(
                format!("/download/v{version}/{}", zan_self::SIGNATURE),
                signature.into_bytes(),
            );
        }
        files.insert(
            format!("/download/v{version}/sha256.sum"),
            sums.into_bytes(),
        );
        files.insert(format!("/download/v{version}/{asset}"), archive);
        list.push(serde_json::json!({
            "tag_name": format!("v{version}"),
            "draft": false,
            "prerelease": true,
            "assets": [{ "name": asset }, { "name": "sha256.sum" }],
        }));
    }
    list.push(
        serde_json::json!({ "tag_name": "v9.0.0", "draft": true, "assets": [{ "name": asset }] }),
    );
    let list = serde_json::to_vec(&list).unwrap();
    let files = Arc::new(files);
    Server::start(move |_, request| {
        let path = request.path.split('?').next().unwrap_or_default();
        if path == "/releases" {
            return Reply::ok(&list);
        }
        match files.get(path) {
            Some(body) => Reply::ok(body),
            None => Reply::status(404),
        }
    })
}

fn source(server: &Server) -> Source {
    Source {
        api: server.url("/releases"),
        download: server.url("/download"),
        token: None,
        latest: None,
        key: zan_self::RELEASE_KEY.into(),
    }
}

fn downloads(server: &Server) -> usize {
    server
        .requests()
        .iter()
        .filter(|r| r.path.contains("/download/"))
        .count()
}

#[test]
fn updates_binary_proxies_and_receipt() {
    let mut install = Install::new("0.1.0");
    // The `elan` that zan makes on a machine with no elan is in the receipt
    // too.
    fs::hard_link(install.exe(), install.bin.join("elan")).unwrap();
    install.receipt.proxies.push("elan".into());
    install
        .receipt
        .save(&install.home.join(zan_self::RECEIPT))
        .unwrap();
    let server = serve(&["0.1.0", "0.2.0", "0.1.5", "0.3.0-rc.1"], None);
    let result = update(
        &client(),
        &source(&server),
        &install.home,
        &install.exe(),
        &v("0.1.0"),
        &UpdateOptions::default(),
    )
    .unwrap();
    assert_eq!(result.to, v("0.2.0"));
    assert!(!result.is_downgrade() && !result.is_up_to_date());
    assert_eq!(
        result.relinked,
        ["lean", "lake", "elan"].map(|name| install.bin.join(name))
    );
    assert_eq!(result.asset, zan_self::archive_name(TARGET));
    assert_eq!(result.sha256.len(), 64);
    assert_eq!(fs::read(install.exe()).unwrap(), fake_zan("0.2.0"));
    assert!(same_file(&install.exe(), &install.bin.join("lean")));
    assert!(same_file(&install.exe(), &install.bin.join("lake")));
    assert!(same_file(&install.exe(), &install.bin.join("elan")));
    assert!(!install.bin.join("zanx").exists());
    let receipt = zan_self::Receipt::load(&install.home.join(zan_self::RECEIPT))
        .unwrap()
        .unwrap();
    assert_eq!(receipt.version, "0.2.0");
    let names: Vec<_> = fs::read_dir(&install.bin)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(names.len(), 4, "{names:?}");
}

#[test]
fn pre_release_only_from_a_pre_release() {
    let install = Install::new("0.3.0-rc.0");
    let server = serve(&["0.2.0", "0.3.0-rc.1"], None);
    let result = update(
        &client(),
        &source(&server),
        &install.home,
        &install.exe(),
        &v("0.3.0-rc.0"),
        &UpdateOptions::default(),
    )
    .unwrap();
    assert_eq!(result.to, v("0.3.0-rc.1"));
    assert_eq!(fs::read(install.exe()).unwrap(), fake_zan("0.3.0-rc.1"));
}

#[test]
fn dry_run_and_up_to_date_change_nothing() {
    let install = Install::new("0.1.0");
    let server = serve(&["0.1.0", "0.2.0"], None);
    let options = UpdateOptions {
        version: None,
        dry_run: true,
    };
    let exe = install.exe();
    let result = update(
        &client(),
        &source(&server),
        &install.home,
        &exe,
        &v("0.1.0"),
        &options,
    )
    .unwrap();
    assert!(result.dry_run);
    assert_eq!(result.to, v("0.2.0"));
    assert_eq!(fs::read(&exe).unwrap(), fake_zan("0.1.0"));
    let options = UpdateOptions::default();
    let result = update(
        &client(),
        &source(&server),
        &install.home,
        &exe,
        &v("0.2.0"),
        &options,
    )
    .unwrap();
    assert!(result.is_up_to_date());
    assert_eq!(downloads(&server), 0);
}

#[test]
fn pinned_version_can_downgrade() {
    let install = Install::new("0.2.0");
    let server = serve(&["0.1.0", "0.2.0"], None);
    let options = UpdateOptions {
        version: Some(v("0.1.0")),
        dry_run: false,
    };
    let result = update(
        &client(),
        &source(&server),
        &install.home,
        &install.exe(),
        &v("0.2.0"),
        &options,
    )
    .unwrap();
    assert!(result.is_downgrade());
    assert_eq!(fs::read(install.exe()).unwrap(), fake_zan("0.1.0"));
    // A pinned version does not need the release list.
    assert!(
        server
            .requests()
            .iter()
            .all(|r| !r.path.starts_with("/releases"))
    );
}

#[test]
fn bad_checksum_changes_nothing() {
    let install = Install::new("0.1.0");
    let server = serve(&["0.2.0"], Some("0.2.0"));
    let err = update(
        &client(),
        &source(&server),
        &install.home,
        &install.exe(),
        &v("0.1.0"),
        &UpdateOptions::default(),
    )
    .unwrap_err();
    assert!(matches!(err, Error::Checksum { .. }), "{err}");
    assert_eq!(err.code(), Code::VerifyFailed);
    assert_eq!(fs::read(install.exe()).unwrap(), fake_zan("0.1.0"));
    assert!(same_file(&install.exe(), &install.bin.join("lean")));
    assert_eq!(fs::read_dir(&install.bin).unwrap().count(), 3);
}

/// Update from 0.5.0 to 0.6.0 with the public key `key`.
fn update_signed(install: &Install, server: &Server, key: &str) -> Result<zan_self::Update, Error> {
    let source = Source {
        key: key.into(),
        ..source(server)
    };
    update(
        &client(),
        &source,
        &install.home,
        &install.exe(),
        &v("0.5.0"),
        &UpdateOptions::default(),
    )
}

#[test]
fn a_signed_release_installs() {
    let install = Install::new("0.5.0");
    let signer = Signer::new();
    let server = serve_signed(&["0.6.0"], None, |version, sums| {
        Some(signer.sign(version, sums))
    });
    let result = update_signed(&install, &server, &signer.key).unwrap();
    assert_eq!(result.to, v("0.6.0"));
    assert_eq!(fs::read(install.exe()).unwrap(), fake_zan("0.6.0"));
}

#[test]
fn a_release_without_a_good_signature_changes_nothing() {
    let signer = Signer::new();
    let other = Signer::new();
    let refused = |sign: &dyn Fn(&str, &[u8]) -> Option<String>, wanted: &str| {
        let install = Install::new("0.5.0");
        let server = serve_signed(&["0.6.0"], None, sign);
        let err = update_signed(&install, &server, &signer.key).unwrap_err();
        assert!(matches!(err, Error::Signature { .. }), "{err}");
        assert_eq!(err.code(), Code::VerifyFailed);
        assert_eq!(
            err.to_string(),
            format!("the signature of zan 0.6.0 is not valid: {wanted}")
        );
        assert_eq!(fs::read(install.exe()).unwrap(), fake_zan("0.5.0"));
        // zan does not download the archive.
        assert_eq!(downloads(&server), 2);
    };
    refused(&|_, _| None, "the release has no `sha256.sum.minisig`");
    refused(
        &|_, _| Some("<html></html>".into()),
        "it is not a signature of minisign",
    );
    refused(
        &|version, sums| Some(other.sign(version, sums)),
        "it is from a different key",
    );
    // The signature of another checksum file.
    refused(
        &|version, _| Some(signer.sign(version, b"other sums")),
        "it is not the signature of this checksum file",
    );
    // An old release in the place of the new one.
    refused(
        &|_, sums| Some(signer.sign("0.5.9", sums)),
        "it is for `zan 0.5.9`, not for `zan 0.6.0`",
    );
}

#[test]
fn unknown_version() {
    let install = Install::new("0.1.0");
    let server = serve(&["0.2.0"], None);
    let options = UpdateOptions {
        version: Some(v("0.4.0")),
        dry_run: false,
    };
    let err = update(
        &client(),
        &source(&server),
        &install.home,
        &install.exe(),
        &v("0.1.0"),
        &options,
    )
    .unwrap_err();
    assert!(matches!(err, Error::UnknownVersion(_)), "{err}");
    assert_eq!(err.code(), Code::VersionNotFound);
}

#[test]
fn refuses_without_receipt_or_for_another_zan() {
    let install = Install::new("0.1.0");
    let server = serve(&["0.2.0"], None);
    let other = install.path("other/zan");
    fs::create_dir_all(other.parent().unwrap()).unwrap();
    fs::write(&other, fake_zan("0.1.0")).unwrap();
    let err = update(
        &client(),
        &source(&server),
        &install.home,
        &other,
        &v("0.1.0"),
        &UpdateOptions::default(),
    )
    .unwrap_err();
    assert!(matches!(err, Error::OtherInstall { .. }), "{err}");
    fs::remove_file(install.home.join(zan_self::RECEIPT)).unwrap();
    let err = update(
        &client(),
        &source(&server),
        &install.home,
        &install.exe(),
        &v("0.1.0"),
        &UpdateOptions::default(),
    )
    .unwrap_err();
    assert!(matches!(err, Error::NoReceipt { .. }), "{err}");
    assert_eq!(err.code(), Code::SettingInvalid);
    assert!(server.requests().is_empty());
}
