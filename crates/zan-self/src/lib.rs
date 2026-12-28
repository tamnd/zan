//! `zan self update`, `zan self install` and `zan self uninstall`.
//!
//! The installers (`install.sh` and `install.ps1`) put the `zan` binary and
//! its proxy links in one directory and write an install receipt. This crate
//! reads the receipt. [`update`] downloads a release from GitHub, checks its
//! SHA-256 against the checksum file of the release, checks the signature of
//! that file, and then replaces the binary and the proxies. [`uninstall`] removes what the installer added.
//!
//! zan does not change the programs of elan, except when the user asks for
//! [`take_over`]. [`restore`] gives each file back. A zan that a package manager
//! installed has no receipt. `zan self update` then tells the user to use
//! the package manager, and [`uninstall`] keeps the binary. `cargo install`
//! gives only the binary, so [`link_proxies`] makes the proxies next to it.

#![cfg_attr(not(test), warn(clippy::disallowed_methods))]

mod archive;
mod error;
mod proxies;
mod receipt;
mod release;
mod replace;
mod signature;
mod takeover;
mod uninstall;
mod update;
mod version;

pub use archive::{MAX_BINARY, extract};
pub use error::Error;
pub use proxies::{
    Linked, find_elan, find_proxies, is_zan_binary, link_proxies, proxy_path, remove_proxies,
};
pub use receipt::{
    DEFAULT_PROXIES, ELAN_PROXY, Manager, PathEdit, RECEIPT, Receipt, SCHEMA, zan_home,
};
pub use release::{
    DEFAULT_API, DEFAULT_DOWNLOAD, DEFAULT_LATEST, DEFAULT_MIRROR, MAX_ARCHIVE, Release, Source,
    find_checksum, parse_releases,
};
pub use replace::{Replaced, cleanup_old, same_file};
pub use signature::{RELEASE_KEY, SIGNATURE, is_signed};
pub use takeover::{
    Restored, Status, TAKEOVER, TakenOver, original_elan, own_takeovers, restore, take_over,
    takeover_status, takeovers,
};
pub use uninstall::{Plan, Removed, plan_uninstall, uninstall};
pub use update::{Update, UpdateOptions, update};
pub use version::Version;

/// The file name of the lock that `zan self` commands hold in `$ZAN_HOME`.
pub const LOCK: &str = "self.lock";

/// The target triple of this binary, if zan publishes a release build for it.
pub const TARGET: Option<&str> = target();

const fn target() -> Option<&'static str> {
    if cfg!(all(
        target_arch = "x86_64",
        target_os = "linux",
        target_env = "gnu"
    )) {
        Some("x86_64-unknown-linux-gnu")
    } else if cfg!(all(
        target_arch = "aarch64",
        target_os = "linux",
        target_env = "gnu"
    )) {
        Some("aarch64-unknown-linux-gnu")
    } else if cfg!(all(
        target_arch = "x86_64",
        target_os = "linux",
        target_env = "musl"
    )) {
        Some("x86_64-unknown-linux-musl")
    } else if cfg!(all(
        target_arch = "aarch64",
        target_os = "linux",
        target_env = "musl"
    )) {
        Some("aarch64-unknown-linux-musl")
    } else if cfg!(all(target_arch = "aarch64", target_os = "macos")) {
        Some("aarch64-apple-darwin")
    } else if cfg!(all(target_arch = "x86_64", target_os = "macos")) {
        Some("x86_64-apple-darwin")
    } else if cfg!(all(
        target_arch = "x86_64",
        target_os = "windows",
        target_env = "msvc"
    )) {
        Some("x86_64-pc-windows-msvc")
    } else {
        None
    }
}

/// The file name of the release archive for `target`.
///
/// ```
/// assert_eq!(zan_self::archive_name("x86_64-pc-windows-msvc"), "zan-x86_64-pc-windows-msvc.zip");
/// assert_eq!(zan_self::archive_name("aarch64-apple-darwin"), "zan-aarch64-apple-darwin.tar.gz");
/// ```
pub fn archive_name(target: &str) -> String {
    if target.contains("windows") {
        format!("zan-{target}.zip")
    } else {
        format!("zan-{target}.tar.gz")
    }
}

/// The path of the binary in the release archive for `target`.
///
/// ```
/// assert_eq!(zan_self::binary_member("x86_64-unknown-linux-gnu"), "zan-x86_64-unknown-linux-gnu/zan");
/// ```
pub fn binary_member(target: &str) -> String {
    if target.contains("windows") {
        format!("zan-{target}/zan.exe")
    } else {
        format!("zan-{target}/zan")
    }
}

/// The receipt in `home` and the receipt path. The receipt must exist and
/// must be for `exe`, the running zan or one of its proxies.
pub(crate) fn load_receipt(
    home: &std::path::Path,
    exe: &std::path::Path,
    uninstall: bool,
) -> Result<(Receipt, std::path::PathBuf), Error> {
    let path = home.join(RECEIPT);
    let Some(receipt) = Receipt::load(&path)? else {
        return Err(Error::NoReceipt {
            path,
            exe: exe.to_owned(),
            manager: Manager::detect(exe),
            uninstall,
        });
    };
    let binary = receipt.binary_path();
    if !same_file(&binary, exe) && !receipt.has_proxy(exe) {
        return Err(Error::OtherInstall {
            receipt_dir: receipt.install_dir.clone(),
            exe: exe.to_owned(),
        });
    }
    Ok((receipt, path))
}

/// Take the lock of `zan self` in `home`.
pub(crate) fn lock(home: &std::path::Path) -> Result<zan_fs::LockFile, Error> {
    std::fs::create_dir_all(home).map_err(Error::io("create directory", home))?;
    zan_fs::LockOptions::exclusive()
        .lock(&home.join(LOCK), |_| {})
        .map_err(Error::Lock)
}

/// True if `name` ends with `suffix`, with ASCII case ignored.
pub(crate) fn ends_with(name: &str, suffix: &str) -> bool {
    let (name, suffix) = (name.as_bytes(), suffix.as_bytes());
    name.len() >= suffix.len() && name[name.len() - suffix.len()..].eq_ignore_ascii_case(suffix)
}
