//! `zan self uninstall` on a fake installation.

mod common;

use std::ffi::OsString;
use std::fs;
use std::path::PathBuf;

use common::Install;
use zan_errors::Code;
use zan_self::{Error, PathEdit, plan_uninstall, uninstall};

fn env(pairs: Vec<(&'static str, PathBuf)>) -> impl Fn(&str) -> Option<OsString> {
    move |name| {
        pairs
            .iter()
            .find(|(k, _)| *k == name)
            .map(|(_, v)| v.clone().into_os_string())
    }
}

/// An installation with profile edits, a foreign `leanc`, a store, settings
/// and an elan home.
fn setup() -> Install {
    let mut install = Install::new("0.1.0");
    install.receipt.proxies.push("leanc".into());
    fs::write(install.bin.join("leanc"), "not zan").unwrap();
    let profile = install.path(".profile");
    fs::write(
        &profile,
        "export A=1\nexport PATH=\"/x:$PATH\" # zan\nexport B=2\n",
    )
    .unwrap();
    install.add_edit(PathEdit::Line {
        file: profile,
        line: "export PATH=\"/x:$PATH\" # zan".into(),
    });
    let fish = install.path(".config/fish/conf.d/zan.fish");
    fs::create_dir_all(fish.parent().unwrap()).unwrap();
    fs::write(&fish, "fish_add_path /x\n").unwrap();
    install.add_edit(PathEdit::File(fish));
    for dir in [".cache/zan/toolchains", ".config/zan", ".elan/toolchains"] {
        fs::create_dir_all(install.path(dir)).unwrap();
    }
    fs::write(install.path(".cache/zan/toolchains/lean"), [0; 100]).unwrap();
    fs::write(install.path(".config/zan/zan.toml"), "x = 1\n").unwrap();
    fs::write(install.path(".elan/settings.toml"), "elan\n").unwrap();
    install
}

fn lookup(install: &Install) -> impl Fn(&str) -> Option<OsString> {
    env(vec![
        ("HOME", install.root.path().to_owned()),
        ("USERPROFILE", install.root.path().to_owned()),
    ])
}

#[test]
fn removes_binary_links_and_profile_lines() {
    let install = setup();
    let plan = plan_uninstall(&install.home, &install.exe(), &[], lookup(&install)).unwrap();
    assert_eq!(
        plan.proxies,
        [install.bin.join("lean"), install.bin.join("lake")]
    );
    assert_eq!(plan.kept, [install.bin.join("leanc")]);
    assert_eq!(plan.purge.len(), 0);
    let removed = uninstall(&plan).unwrap();
    assert_eq!(removed.files.len(), 3);
    assert_eq!(removed.path_edits.len(), 2);
    assert!(!install.exe().exists());
    assert!(!install.bin.join("lean").exists());
    assert_eq!(
        fs::read_to_string(install.bin.join("leanc")).unwrap(),
        "not zan"
    );
    assert_eq!(
        fs::read_to_string(install.path(".profile")).unwrap(),
        "export A=1\nexport B=2\n"
    );
    assert!(!install.path(".config/fish/conf.d/zan.fish").exists());
    assert!(!install.home.exists());
    assert!(install.path(".cache/zan/toolchains/lean").exists());
    assert!(install.path(".config/zan/zan.toml").exists());
}

#[test]
fn purge_removes_data_and_keeps_elan() {
    let install = setup();
    let purge = [
        install.path(".cache/zan"),
        install.path(".config/zan"),
        install.home.clone(),
        install.path(".cache/zan/toolchains"),
    ];
    let plan = plan_uninstall(&install.home, &install.exe(), &purge, lookup(&install)).unwrap();
    assert_eq!(plan.purge.len(), 3, "{:?}", plan.purge);
    assert!(plan.purge_bytes() >= 106);
    let removed = uninstall(&plan).unwrap();
    assert_eq!(removed.purged.len(), 3);
    assert!(!install.path(".cache/zan").exists());
    assert!(!install.path(".config/zan").exists());
    assert!(!install.home.exists());
    assert_eq!(
        fs::read_to_string(install.path(".elan/settings.toml")).unwrap(),
        "elan\n"
    );
    assert!(install.path(".elan/toolchains").is_dir());
}

#[test]
fn refuses_unsafe_purges() {
    let install = setup();
    let exe = install.exe();
    let check =
        |dir: PathBuf| plan_uninstall(&install.home, &exe, &[dir], lookup(&install)).unwrap_err();
    let err = check(install.path(".elan"));
    assert!(matches!(err, Error::ElanDir(_)), "{err}");
    let err = check(install.path(".elan/toolchains"));
    assert!(matches!(err, Error::ElanDir(_)), "{err}");
    let err = check(install.root.path().to_owned());
    assert!(matches!(err, Error::UnsafePurge(_)), "{err}");
    let err = check(install.bin.clone());
    assert!(matches!(err, Error::UnsafePurge(_)), "{err}");
    let err = check(PathBuf::from("relative"));
    assert!(matches!(err, Error::UnsafePurge(_)), "{err}");
    assert_eq!(err.code(), Code::SettingInvalid);
    assert!(install.exe().exists());
}

#[test]
fn refuses_an_install_in_elan_home() {
    let install = setup();
    let elan = install.bin.parent().unwrap().to_owned();
    let lookup = env(vec![
        ("HOME", install.root.path().join("h")),
        ("ELAN_HOME", elan),
    ]);
    let err = plan_uninstall(&install.home, &install.exe(), &[], lookup).unwrap_err();
    assert!(matches!(err, Error::ElanDir(_)), "{err}");
}

#[test]
fn no_receipt_names_the_package_manager() {
    let tmp = tempfile::tempdir().unwrap();
    let exe = tmp.path().join("Cellar/zan/0.1.0/bin/zan");
    let err = plan_uninstall(tmp.path(), &exe, &[], |_| None).unwrap_err();
    let diagnostic = err.to_diagnostic();
    assert_eq!(diagnostic.hints(), ["Run `brew uninstall zan`"]);
}
