//! The proxies next to a zan binary that has no install receipt.
//!
//! `cargo install zan`, `cargo binstall zan` and a downloaded binary give
//! only `zan`. `zan self install` makes the proxies next to it, as
//! `install.sh` does: a hard link to the binary for each name in
//! [`DEFAULT_PROXIES`], or a copy if the file system has no hard links.
//!
//! A proxy is a file of zan if it is the binary (a hard link), has the same
//! bytes (a copy), or is a symlink to the binary. `cargo install` writes a
//! new file for each update, so the hard links of the older zan stay behind.
//! zan finds them with [`is_zan_binary`] and links them again.
//!
//! [`DEFAULT_PROXIES`]: crate::DEFAULT_PROXIES

use std::ffi::OsString;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};

use crate::replace::{has_bytes, relink, same_file, temp_path};
use crate::uninstall::{elan_home, is_inside, remove_file};
use crate::{ELAN_PROXY, Error};

/// The bytes that each zan binary has. [`is_zan_binary`] looks for them.
///
/// Do not change the text. A zan with a different text does not know the
/// proxies of older versions.
static MARKER: [u8; 40] = *b"zan-proxy-marker 5c1e: zan self install.";

/// Tell if the file at `path` is a zan binary of any version that has
/// `zan self install`.
pub fn is_zan_binary(path: &Path) -> bool {
    let marker = std::hint::black_box(&MARKER);
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() || meta.len() > crate::MAX_BINARY {
        return false;
    }
    let mut data = Vec::new();
    if File::open(path)
        .and_then(|mut f| f.read_to_end(&mut data))
        .is_err()
    {
        return false;
    }
    data.windows(marker.len()).any(|w| w == marker)
}

/// The path of the proxy `name` next to the binary `exe`. On Windows the
/// file has the `.exe` suffix of the binary.
pub fn proxy_path(exe: &Path, name: &str) -> PathBuf {
    let dir = exe.parent().unwrap_or(Path::new("."));
    let windows = exe
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("exe"));
    dir.join(if windows {
        format!("{name}.exe")
    } else {
        name.to_owned()
    })
}

/// What zan finds at the path of a proxy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Found {
    /// No file.
    Missing,
    /// The binary, a copy of it or a symlink to it.
    Current,
    /// A zan binary of another version.
    Older,
    /// A file that is not zan.
    Other,
}

fn find(path: &Path, exe: &Path, current: &mut Option<Vec<u8>>) -> Found {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return Found::Missing;
    };
    if meta.file_type().is_symlink() {
        return if same_file(path, exe) {
            Found::Current
        } else {
            Found::Other
        };
    }
    if !meta.is_file() {
        return Found::Other;
    }
    if same_file(path, exe) {
        return Found::Current;
    }
    if current.is_none() {
        *current = Some(fs::read(exe).unwrap_or_default());
    }
    if current
        .as_deref()
        .is_some_and(|data| !data.is_empty() && has_bytes(path, data))
    {
        return Found::Current;
    }
    if is_zan_binary(path) {
        Found::Older
    } else {
        Found::Other
    }
}

/// The result of [`link_proxies`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Linked {
    /// The proxies that zan made.
    pub made: Vec<PathBuf>,
    /// The proxies of an older zan that now link to this binary.
    pub relinked: Vec<PathBuf>,
    /// The proxies that already were this binary.
    pub unchanged: Vec<PathBuf>,
    /// The files that zan kept, because they are not zan.
    pub kept: Vec<PathBuf>,
}

impl Linked {
    /// Tell if zan changed no file.
    pub fn is_unchanged(&self) -> bool {
        self.made.is_empty() && self.relinked.is_empty()
    }
}

/// Refuse a binary in the home of elan, because zan never changes the
/// files of elan.
fn check_dir(exe: &Path, lookup: &impl Fn(&str) -> Option<OsString>) -> Result<(), Error> {
    let dir = exe.parent().unwrap_or(Path::new("."));
    match elan_home(lookup) {
        Some(elan) if is_inside(dir, &elan) => Err(Error::ElanDir(dir.to_owned())),
        _ => Ok(()),
    }
}

/// Find the directory of an elan on this machine: the home of elan, or a
/// directory on `PATH` that has an `elan` that is not zan.
///
/// zan can write `settings.toml` in the home of elan, so a home with only
/// that file is no elan. An `elan` next to `exe` that is not zan counts too.
/// `lookup` reads an environment variable.
pub fn find_elan(exe: &Path, lookup: impl Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
    if let Some(home) = elan_home(&lookup)
        && (home.join("bin").is_dir() || home.join("toolchains").is_dir())
    {
        return Some(home);
    }
    let own = exe.parent().unwrap_or(Path::new(".")).to_owned();
    let path = lookup("PATH").unwrap_or_default();
    let name = format!("{ELAN_PROXY}{}", std::env::consts::EXE_SUFFIX);
    std::iter::once(own)
        .chain(std::env::split_paths(&path).filter(|dir| !dir.as_os_str().is_empty()))
        .find(|dir| {
            let file = dir.join(&name);
            file.is_file() && !is_zan_binary(&file)
        })
}

/// Make the proxies `names` next to the binary `exe`.
///
/// A missing proxy becomes a hard link to `exe`, or a copy. A proxy of an
/// older zan is linked again. zan keeps a file that is not zan, and it does
/// not change a proxy that already is `exe`, so a second run changes
/// nothing. zan refuses a directory in the home of elan. `lookup` reads an
/// environment variable.
pub fn link_proxies(
    exe: &Path,
    names: &[&str],
    lookup: impl Fn(&str) -> Option<OsString>,
) -> Result<Linked, Error> {
    check_dir(exe, &lookup)?;
    let dir = exe.parent().unwrap_or(Path::new("."));
    let binary = exe
        .file_name()
        .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
    let temp = temp_path(dir, "link", &binary);
    let mut current = None;
    let mut linked = Linked::default();
    for name in names {
        let path = proxy_path(exe, name);
        match find(&path, exe, &mut current) {
            Found::Current => linked.unchanged.push(path),
            Found::Other => linked.kept.push(path),
            Found::Missing => {
                relink(exe, &path, &temp)?;
                linked.made.push(path);
            }
            Found::Older => {
                relink(exe, &path, &temp)?;
                linked.relinked.push(path);
            }
        }
    }
    Ok(linked)
}

/// The proxies `names` next to `exe` that are files of zan: this binary, a
/// copy, a symlink to it or a zan binary of another version.
pub fn find_proxies(exe: &Path, names: &[&str]) -> Vec<PathBuf> {
    let mut current = None;
    names
        .iter()
        .map(|name| proxy_path(exe, name))
        .filter(|path| matches!(find(path, exe, &mut current), Found::Current | Found::Older))
        .collect()
}

/// Remove the proxies that [`find_proxies`] finds, and give their paths.
/// zan refuses a directory in the home of elan. Windows does not delete a
/// hard link of the running zan, so zan renames it and deletes it after zan
/// exits.
pub fn remove_proxies(
    exe: &Path,
    names: &[&str],
    lookup: impl Fn(&str) -> Option<OsString>,
) -> Result<Vec<PathBuf>, Error> {
    check_dir(exe, &lookup)?;
    let found = find_proxies(exe, names);
    for path in &found {
        remove_file(path)?;
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn no_env(_: &str) -> Option<OsString> {
        None
    }

    /// A fake zan binary: the marker and some bytes.
    fn binary(dir: &Path, extra: &str) -> PathBuf {
        let exe = dir.join(if cfg!(windows) { "zan.exe" } else { "zan" });
        let mut data = b"head ".to_vec();
        data.extend_from_slice(&MARKER);
        data.extend_from_slice(extra.as_bytes());
        fs::write(&exe, data).unwrap();
        exe
    }

    #[test]
    fn the_marker_is_found() {
        let tmp = tempfile::tempdir().unwrap();
        let exe = binary(tmp.path(), "1");
        assert!(is_zan_binary(&exe));
        let other = tmp.path().join("other");
        fs::write(&other, "zan-proxy-marker but not all of it").unwrap();
        assert!(!is_zan_binary(&other));
        assert!(!is_zan_binary(&tmp.path().join("missing")));
        assert!(!is_zan_binary(tmp.path()));
    }

    #[test]
    fn proxy_names() {
        let unix = proxy_path(Path::new("/u/bin/zan"), "lean");
        assert_eq!(unix, Path::new("/u/bin/lean"));
        let windows = proxy_path(Path::new("C:/u/bin/zan.EXE"), "lake");
        assert_eq!(windows, Path::new("C:/u/bin/lake.exe"));
    }

    #[test]
    fn links_keeps_and_changes_nothing_the_second_time() {
        let tmp = tempfile::tempdir().unwrap();
        let exe = binary(tmp.path(), "new");
        let names = ["lean", "lake", "leanc", "leanmake"];
        // `lake` is a proxy of an older zan, `leanc` is another program and
        // `leanmake` is a copy of this zan.
        let older = tmp.path().join("older");
        fs::create_dir(&older).unwrap();
        let older = binary(&older, "old");
        fs::copy(&older, proxy_path(&exe, "lake")).unwrap();
        fs::write(proxy_path(&exe, "leanc"), "#!/bin/sh\n").unwrap();
        fs::copy(&exe, proxy_path(&exe, "leanmake")).unwrap();

        let linked = link_proxies(&exe, &names, no_env).unwrap();
        assert_eq!(linked.made, [proxy_path(&exe, "lean")]);
        assert_eq!(linked.relinked, [proxy_path(&exe, "lake")]);
        assert_eq!(linked.kept, [proxy_path(&exe, "leanc")]);
        assert_eq!(linked.unchanged, [proxy_path(&exe, "leanmake")]);
        assert_eq!(
            fs::read(proxy_path(&exe, "lake")).unwrap(),
            fs::read(&exe).unwrap()
        );
        assert_eq!(fs::read(proxy_path(&exe, "leanc")).unwrap(), b"#!/bin/sh\n");
        if cfg!(unix) {
            assert!(same_file(&exe, &proxy_path(&exe, "lean")));
        }

        let again = link_proxies(&exe, &names, no_env).unwrap();
        assert!(again.is_unchanged(), "{again:?}");
        assert_eq!(again.unchanged.len(), 3);
        assert_eq!(again.kept, [proxy_path(&exe, "leanc")]);

        let mut found = find_proxies(&exe, &names);
        found.sort();
        let mut want = ["lean", "lake", "leanmake"]
            .map(|n| proxy_path(&exe, n))
            .to_vec();
        want.sort();
        assert_eq!(found, want);
        let removed = remove_proxies(&exe, &names, no_env).unwrap();
        assert_eq!(removed.len(), 3);
        assert!(exe.exists());
        assert!(proxy_path(&exe, "leanc").exists());
        assert!(!proxy_path(&exe, "lean").exists());
        let left: Vec<_> = fs::read_dir(tmp.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .filter(|n| n.starts_with('.'))
            .collect();
        assert!(left.is_empty(), "{left:?}");
    }

    #[test]
    fn finds_an_elan_and_not_a_zan() {
        let tmp = tempfile::tempdir().unwrap();
        let bin = tmp.path().join("bin");
        let other = tmp.path().join("other");
        let home = tmp.path().join("elan-home");
        for dir in [&bin, &other, &home] {
            fs::create_dir(dir).unwrap();
        }
        let exe = binary(&bin, "x");
        let path = std::env::join_paths([&bin, &other]).unwrap();
        let find = || {
            find_elan(&exe, |name| match name {
                "ELAN_HOME" => Some(home.clone().into_os_string()),
                "PATH" => Some(path.clone()),
                _ => None,
            })
        };
        assert_eq!(find(), None);
        // The `elan` of zan, here and in another directory, is no elan. zan
        // writes `settings.toml` for `elan default`.
        fs::copy(&exe, proxy_path(&exe, "elan")).unwrap();
        fs::copy(
            &exe,
            proxy_path(&other.join(exe.file_name().unwrap()), "elan"),
        )
        .unwrap();
        fs::write(home.join("settings.toml"), "version = \"12\"\n").unwrap();
        assert_eq!(find(), None);
        fs::write(
            proxy_path(&other.join(exe.file_name().unwrap()), "elan"),
            "elan",
        )
        .unwrap();
        assert_eq!(find(), Some(other.clone()));
        fs::write(proxy_path(&exe, "elan"), "elan").unwrap();
        assert_eq!(find(), Some(bin.clone()));
        fs::create_dir(home.join("toolchains")).unwrap();
        assert_eq!(find(), Some(home.clone()));
    }

    #[test]
    fn refuses_the_home_of_elan() {
        let tmp = tempfile::tempdir().unwrap();
        let bin = tmp.path().join(".elan").join("bin");
        fs::create_dir_all(&bin).unwrap();
        let exe = binary(&bin, "x");
        let elan = tmp.path().join(".elan").into_os_string();
        let lookup = |name: &str| (name == "ELAN_HOME").then(|| elan.clone());
        let err = link_proxies(&exe, &["lean"], lookup).unwrap_err();
        assert!(matches!(err, Error::ElanDir(_)), "{err}");
        let err = remove_proxies(&exe, &["lean"], lookup).unwrap_err();
        assert!(matches!(err, Error::ElanDir(_)), "{err}");
        assert!(!proxy_path(&exe, "lean").exists());
    }

    #[cfg(unix)]
    #[test]
    fn symlinks() {
        let tmp = tempfile::tempdir().unwrap();
        let exe = binary(tmp.path(), "x");
        std::os::unix::fs::symlink("zan", proxy_path(&exe, "lean")).unwrap();
        std::os::unix::fs::symlink("/bin/sh", proxy_path(&exe, "lake")).unwrap();
        let linked = link_proxies(&exe, &["lean", "lake"], no_env).unwrap();
        assert_eq!(linked.unchanged, [proxy_path(&exe, "lean")]);
        assert_eq!(linked.kept, [proxy_path(&exe, "lake")]);
        assert_eq!(
            find_proxies(&exe, &["lean", "lake"]),
            [proxy_path(&exe, "lean")]
        );
    }
}
