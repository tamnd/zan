//! Put a new binary in place of the installed one, and link the proxies to it.
//!
//! zan writes the new binary next to the old one and renames it over the
//! old one, so a crash leaves either the old or the new binary and never a
//! part of a file. Windows does not let a program replace a running
//! executable, but it lets it rename one. On Windows zan first renames the
//! old file to `<name>.old-<pid>` and deletes it on a later run.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use crate::{Error, Receipt, Version};

/// The proxies after a new binary replaced the old one in
/// [`update`](crate::update). [`Update`](crate::Update) gives the same
/// two lists.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Replaced {
    /// The proxies that now link to the new binary.
    pub relinked: Vec<PathBuf>,
    /// The proxies that zan did not change, because they are not links to
    /// zan. A symlink to zan is in this list too, because it already points
    /// to the new binary.
    pub kept: Vec<PathBuf>,
}

/// Tell if `a` and `b` are the same file. On Unix zan compares the device
/// and the inode, so a hard link is the same file. On Windows zan compares
/// the canonical paths.
pub fn same_file(a: &Path, b: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        match (fs::metadata(a), fs::metadata(b)) {
            (Ok(a), Ok(b)) => a.dev() == b.dev() && a.ino() == b.ino(),
            _ => false,
        }
    }
    #[cfg(not(unix))]
    {
        match (fs::canonicalize(a), fs::canonicalize(b)) {
            (Ok(a), Ok(b)) => a == b,
            _ => false,
        }
    }
}

/// Tell if the file at `path` has exactly the bytes `data`.
pub(crate) fn has_bytes(path: &Path, data: &[u8]) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    if meta.len() != data.len() as u64 {
        return false;
    }
    let mut buf = Vec::with_capacity(data.len());
    File::open(path)
        .and_then(|mut f| f.read_to_end(&mut buf))
        .is_ok_and(|_| buf == data)
}

/// Tell if the proxy at `path` is a hard link to the binary or a copy of it.
/// `binary` is the path and `old` the bytes of the binary.
pub(crate) fn is_zan_file(path: &Path, binary: &Path, old: &[u8]) -> bool {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() => same_file(path, binary) || has_bytes(path, old),
        _ => false,
    }
}

/// Delete the `*.old-*` files that an update on Windows left in `dir`.
/// Errors are ignored, because a file can still be in use.
pub fn cleanup_old(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if name.to_string_lossy().contains(".exe.old-") {
            zan_fs::clean_file(entry.path());
        }
    }
}

/// A temporary file that is removed when it is dropped.
struct Temp(Option<PathBuf>);

impl Temp {
    fn path(&self) -> &Path {
        self.0.as_deref().expect("the temporary file is not taken")
    }

    fn take(mut self) -> PathBuf {
        self.0.take().expect("the temporary file is not taken")
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        if let Some(path) = &self.0 {
            zan_fs::clean_file(path);
        }
    }
}

pub(crate) fn temp_path(dir: &Path, what: &str, binary: &str) -> PathBuf {
    let suffix = if crate::ends_with(binary, ".exe") {
        ".exe"
    } else {
        ""
    };
    dir.join(format!(".zan-{what}-{}{suffix}", std::process::id()))
}

/// Write `data` to a new executable file at `path` and sync it.
fn write_executable(path: &Path, data: &[u8]) -> Result<(), Error> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o755);
    }
    let mut file = options.open(path).map_err(Error::io("create", path))?;
    file.write_all(data).map_err(Error::io("write", path))?;
    file.sync_all().map_err(Error::io("sync", path))?;
    Ok(())
}

/// Run `<path> --version` and check that it prints `zan <version>`.
fn check_version(path: &Path, version: &Version) -> Result<(), Error> {
    let mut tries = 0;
    let output = loop {
        match Command::new(path).arg("--version").output() {
            // Another thread can fork while it holds the file open for
            // writing. Then exec fails with ETXTBSY for a short time.
            Err(e) if e.raw_os_error() == Some(26) && cfg!(unix) && tries < 20 => {
                tries += 1;
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(e) => {
                return Err(Error::BadBinary {
                    version: version.to_string(),
                    output: e.to_string(),
                });
            }
            Ok(output) => break output,
        }
    };
    let stdout = String::from_utf8_lossy(&output.stdout);
    let first = stdout.lines().next().unwrap_or("").trim();
    let want = format!("zan {version}");
    if output.status.success() && (first == want || first.starts_with(&format!("{want} "))) {
        return Ok(());
    }
    let mut got = if first.is_empty() {
        String::from_utf8_lossy(&output.stderr).trim().to_owned()
    } else {
        format!("it printed `{first}`")
    };
    if !output.status.success() {
        got = format!("{got} ({})", output.status);
    }
    Err(Error::BadBinary {
        version: version.to_string(),
        output: got,
    })
}

/// Move `from` to `to`. If `to` exists, it is replaced.
///
/// One rename does this, so `to` exists at all times. Windows does not let a
/// program replace a running executable. If the rename fails there, zan first
/// renames `to` to `<to>.old-<pid>`. If the second rename then fails, zan
/// moves the old file back.
///
/// Another process can hold a file open for a short time without
/// `FILE_SHARE_DELETE`, for example a virus scanner. Then a rename fails, so
/// zan tries each rename again for a short time (see
/// [`zan_fs::rename`]).
pub(crate) fn put(from: &Path, to: &Path) -> Result<(), Error> {
    if cfg!(windows) && to.exists() {
        #[allow(clippy::disallowed_methods, reason = "a failure has its own way below")]
        let replaced = fs::rename(from, to).is_ok();
        if replaced {
            return Ok(());
        }
        let mut aside = to.as_os_str().to_owned();
        aside.push(format!(".old-{}", std::process::id()));
        let aside = PathBuf::from(aside);
        zan_fs::clean_file(&aside);
        zan_fs::rename(to, &aside).map_err(Error::io("rename", to))?;
        if let Err(e) = zan_fs::rename(from, to) {
            let _ = zan_fs::rename(&aside, to);
            return Err(Error::io("rename", from)(e));
        }
        zan_fs::clean_file(&aside);
        return Ok(());
    }
    zan_fs::rename(from, to).map_err(Error::io("rename", from))
}

/// Make `link` a hard link to `binary`, or a copy if hard links fail.
pub(crate) fn relink(binary: &Path, link: &Path, temp: &Path) -> Result<(), Error> {
    zan_fs::clean_file(temp);
    let guard = Temp(Some(temp.to_owned()));
    if fs::hard_link(binary, temp).is_err() {
        fs::copy(binary, temp).map_err(Error::io("copy", binary))?;
    }
    // A rename does nothing if both names are the same file. The guard then
    // removes the temporary name.
    put(guard.path(), link)
}

/// Replace the binary of `receipt` with `data`, which is zan `version`.
///
/// zan checks that the new binary runs and prints its version before it
/// changes anything. Then it renames the new binary over the old one and
/// links each proxy that was a link to (or a copy of) the old binary to the
/// new one.
pub(crate) fn install_binary(
    receipt: &Receipt,
    data: &[u8],
    version: &Version,
) -> Result<Replaced, Error> {
    let dir = &receipt.install_dir;
    let binary = receipt.binary_path();
    let old = fs::read(&binary).map_err(Error::io("read", &binary))?;
    let mut replaced = Replaced::default();
    let mut proxies = Vec::new();
    for name in &receipt.proxies {
        let path = receipt.proxy_path(name);
        if is_zan_file(&path, &binary, &old) {
            proxies.push(path);
        } else if path.exists() || fs::symlink_metadata(&path).is_ok() {
            replaced.kept.push(path);
        }
    }

    let temp = Temp(Some(temp_path(dir, "new", &receipt.binary)));
    write_executable(temp.path(), data)?;
    check_version(temp.path(), version)?;
    put(temp.path(), &binary)?;
    temp.take();

    let link_temp = temp_path(dir, "link", &receipt.binary);
    for proxy in proxies {
        relink(&binary, &proxy, &link_temp)?;
        if !(same_file(&proxy, &binary) || has_bytes(&proxy, data)) {
            return Err(Error::Io {
                op: "link",
                path: proxy,
                source: io::Error::other("the proxy does not point to the new binary"),
            });
        }
        replaced.relinked.push(proxy);
    }
    Ok(replaced)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn script(version: &str) -> Vec<u8> {
        format!("#!/bin/sh\necho 'zan {version}'\n").into_bytes()
    }

    #[test]
    fn replaces_binary_and_links() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let bin = dir.join("zan");
        write_executable(&bin, &script("0.1.0")).unwrap();
        fs::hard_link(&bin, dir.join("lean")).unwrap();
        fs::copy(&bin, dir.join("lake")).unwrap();
        fs::write(dir.join("leanc"), "other").unwrap();
        std::os::unix::fs::symlink("zan", dir.join("zanx")).unwrap();
        let receipt = Receipt {
            installer: "test".into(),
            version: "0.1.0".into(),
            target: "t".into(),
            install_dir: dir.to_owned(),
            binary: "zan".into(),
            proxies: ["lean", "lake", "leanc", "zanx", "leanmake"]
                .map(String::from)
                .to_vec(),
            download_url: None,
            path_edits: Vec::new(),
        };
        let new = script("0.2.0");
        let version: Version = "0.2.0".parse().unwrap();
        let replaced = install_binary(&receipt, &new, &version).unwrap();
        assert_eq!(replaced.relinked, [dir.join("lean"), dir.join("lake")]);
        assert_eq!(replaced.kept, [dir.join("leanc"), dir.join("zanx")]);
        assert_eq!(fs::read(&bin).unwrap(), new);
        assert!(same_file(&bin, &dir.join("lean")));
        assert!(same_file(&bin, &dir.join("lake")));
        assert_eq!(fs::read(dir.join("leanc")).unwrap(), b"other");
        assert!(!dir.join("leanmake").exists());
        let names: Vec<_> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .filter(|n| n.starts_with('.'))
            .collect();
        assert!(names.is_empty(), "{names:?}");
    }

    #[test]
    fn bad_binary_changes_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let bin = dir.join("zan");
        write_executable(&bin, &script("0.1.0")).unwrap();
        let receipt = Receipt {
            installer: "test".into(),
            version: "0.1.0".into(),
            target: "t".into(),
            install_dir: dir.to_owned(),
            binary: "zan".into(),
            proxies: Vec::new(),
            download_url: None,
            path_edits: Vec::new(),
        };
        let version: Version = "0.2.0".parse().unwrap();
        let err = install_binary(&receipt, &script("0.3.0"), &version).unwrap_err();
        assert!(err.to_string().contains("zan 0.3.0"), "{err}");
        let err = install_binary(&receipt, b"\x7fELF not really", &version).unwrap_err();
        assert!(matches!(err, Error::BadBinary { .. }), "{err}");
        assert_eq!(fs::read(&bin).unwrap(), script("0.1.0"));
        assert_eq!(fs::read_dir(dir).unwrap().count(), 1);
    }
}

#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;
    use std::os::windows::fs::OpenOptionsExt;

    const FILE_SHARE_READ: u32 = 1;

    /// A virus scanner, or the agent of a CI host, can read the binary
    /// without `FILE_SHARE_DELETE` while `zan self update` replaces it. The
    /// rename then fails for a short time, and the update must not stop.
    #[test]
    fn an_update_waits_for_a_reader_of_the_binary() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let binary = dir.join("zan.exe");
        let new = dir.join(".zan-new-1.exe");
        fs::write(&binary, b"old").unwrap();
        fs::write(&new, b"new").unwrap();
        let held = OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .open(&binary)
            .unwrap();
        let reader = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            drop(held);
        });
        let result = put(&new, &binary);
        reader.join().unwrap();
        result.unwrap();
        assert_eq!(fs::read(&binary).unwrap(), b"new");
        assert!(!new.exists());
    }
}
