//! `zan self uninstall`.
//!
//! zan removes the files that the receipt names: the binary, the proxies
//! that are links to it and the lines that the installer added to shell
//! profiles. With `--purge` it also removes the store, the settings and
//! `$ZAN_HOME`. If zan took over the names of elan, zan gives them back first.
//! It removes no other file in the home of elan.
//!
//! A zan that another program installed (`cargo install`, Homebrew, Scoop
//! or a downloaded binary) has no receipt. That program owns the binary, so
//! zan keeps it. zan removes only what it made: the proxies that
//! `zan self install` made next to the binary and, with `--purge`, the
//! store, the settings and `$ZAN_HOME`.
//!
//! [`plan_uninstall`] does each check that can fail, so [`uninstall`]
//! starts to remove files only when the plan is complete.
//!
//! The installer can make files and directories that hold only zan: a
//! `~/.profile` with only the PATH line, the install directory and the
//! `conf.d` directory of fish. zan removes a profile that is empty after it
//! removes its line if the receipt says that the installer made it. A
//! profile that was there before the install stays, also when it is empty.
//! zan removes the directories when they are empty.

use std::ffi::OsString;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use crate::proxies::find_proxies;
use crate::replace::is_zan_file;
use crate::takeover::{Restored, own_takeovers, restore_locked};
use crate::{
    DEFAULT_PROXIES, ELAN_PROXY, Error, LOCK, Manager, PathEdit, Receipt, load_receipt, lock,
};

/// What `zan self uninstall` will remove. Make it with [`plan_uninstall`],
/// show it to the user, then give it to [`uninstall`].
#[derive(Debug, Clone)]
pub struct Plan {
    /// The receipt of the installation. `None` if another program installed
    /// zan. zan then keeps the binary.
    pub receipt: Option<Receipt>,
    /// The program that installed zan, if there is no receipt and zan can
    /// tell the program.
    pub manager: Option<Manager>,
    /// The path of the receipt.
    pub receipt_path: PathBuf,
    /// The data directory of zan.
    pub home: PathBuf,
    /// The binary.
    pub binary: PathBuf,
    /// The proxies that are links to zan. zan removes them.
    pub proxies: Vec<PathBuf>,
    /// The files with proxy names that are not links to zan. zan keeps them.
    pub kept: Vec<PathBuf>,
    /// The homes of elan where zan took over the names. zan gives them back.
    pub takeovers: Vec<PathBuf>,
    /// The directories that `--purge` removes, with their sizes in bytes.
    pub purge: Vec<(PathBuf, u64)>,
}

impl Plan {
    /// The total size of the directories that `--purge` removes.
    pub fn purge_bytes(&self) -> u64 {
        self.purge.iter().map(|(_, size)| size).sum()
    }
}

/// What [`uninstall`] removed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Removed {
    /// The binary and the proxies that zan removed.
    pub files: Vec<PathBuf>,
    /// The homes of elan where zan gave the names back.
    pub restored: Vec<Restored>,
    /// The shell profiles and files that zan changed or removed.
    pub path_edits: Vec<PathBuf>,
    /// The directories that zan removed.
    pub purged: Vec<PathBuf>,
    /// Problems that did not stop the removal.
    pub warnings: Vec<String>,
}

pub(crate) fn is_inside(path: &Path, dir: &Path) -> bool {
    path.starts_with(dir)
}

/// The home of elan: `ELAN_HOME`, or `.elan` in the home directory.
pub(crate) fn elan_home(lookup: &impl Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
    let var = |name: &str| lookup(name).filter(|v| !v.is_empty()).map(PathBuf::from);
    var("ELAN_HOME").or_else(|| user_home(lookup).map(|home| home.join(".elan")))
}

fn user_home(lookup: &impl Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
    let var = |name: &str| lookup(name).filter(|v| !v.is_empty()).map(PathBuf::from);
    if cfg!(windows) {
        var("USERPROFILE").or_else(|| var("HOME"))
    } else {
        var("HOME")
    }
}

/// Make the plan to remove the zan that runs as `exe` and has its receipt in
/// `home`.
///
/// `purge` lists the directories that `--purge` removes. An empty list means
/// no purge. zan refuses a directory that is the root, the home directory or
/// a directory that holds or is in the home of elan. `lookup` reads an
/// environment variable, for example `std::env::var_os`.
///
/// If there is no receipt, another program installed zan. The plan then
/// keeps the binary and lists the proxies that are files of zan, unless the
/// package of that program makes the proxies.
///
/// zan checks that it can write in each directory where it removes a file,
/// so that the removal does not stop half done.
pub fn plan_uninstall(
    home: &Path,
    exe: &Path,
    purge: &[PathBuf],
    lookup: impl Fn(&str) -> Option<OsString>,
) -> Result<Plan, Error> {
    let (receipt, receipt_path, manager) = match load_receipt(home, exe, true) {
        Ok((receipt, path)) => (Some(receipt), path, None),
        Err(Error::NoReceipt { path, manager, .. }) => (None, path, manager),
        Err(e) => return Err(e),
    };
    let elan = elan_home(&lookup);
    let elan = elan.as_deref();
    let binary = receipt
        .as_ref()
        .map_or_else(|| exe.to_owned(), Receipt::binary_path);
    let install_dir = binary.parent().unwrap_or(Path::new(".")).to_owned();
    if let Some(elan) = elan
        && is_inside(&install_dir, elan)
    {
        return Err(Error::ElanDir(install_dir));
    }
    let mut proxies = Vec::new();
    let mut kept = Vec::new();
    match &receipt {
        Some(receipt) => {
            let old = fs::read(&binary).map_err(Error::io("read", &binary))?;
            for name in &receipt.proxies {
                let path = receipt.proxy_path(name);
                if is_zan_file(&path, &binary, &old) {
                    proxies.push(path);
                } else if fs::symlink_metadata(&path).is_ok() {
                    kept.push(path);
                }
            }
        }
        // The package of Homebrew, Scoop or WinGet makes the proxies, and
        // the package manager removes them.
        None if manager.is_some_and(Manager::owns_bin_dir) => {}
        None => {
            proxies = find_proxies(exe, &DEFAULT_PROXIES);
            proxies.extend(find_proxies(exe, &[ELAN_PROXY]));
        }
    }

    let user = user_home(&lookup);
    let mut dirs: Vec<(PathBuf, u64)> = Vec::new();
    let mut seen = Seen::default();
    for dir in purge {
        let refused = !dir.is_absolute()
            || dir.parent().is_none()
            || user.as_deref() == Some(dir.as_path())
            || is_inside(&install_dir, dir);
        if refused {
            return Err(Error::UnsafePurge(dir.clone()));
        }
        if let Some(elan) = elan
            && (is_inside(dir, elan) || is_inside(elan, dir))
        {
            return Err(Error::ElanDir(dir.clone()));
        }
        if dirs.iter().any(|(d, _)| d == dir) || fs::symlink_metadata(dir).is_err() {
            continue;
        }
        dirs.push((dir.clone(), dir_size(dir, &mut seen)));
    }
    // Remove a directory before the directories in it, and give each size once.
    dirs.retain(|(d, _)| {
        !purge
            .iter()
            .any(|other| other != d && d.starts_with(other) && other.exists())
    });

    let plan = Plan {
        home: home.to_owned(),
        takeovers: own_takeovers(home, &binary, &lookup),
        binary,
        proxies,
        kept,
        purge: dirs,
        receipt,
        manager,
        receipt_path,
    };
    check_writable(&plan)?;
    Ok(plan)
}

/// Check that zan can write in each directory where [`uninstall`] removes
/// or changes a file. A shell profile can be a link, so zan checks the
/// directory of the file that the link names.
fn check_writable(plan: &Plan) -> Result<(), Error> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    let mut add = |dir: Option<&Path>| {
        if let Some(dir) = dir
            && !dirs.iter().any(|d| d == dir)
        {
            dirs.push(dir.to_owned());
        }
    };
    for path in &plan.proxies {
        add(path.parent());
    }
    for elan in &plan.takeovers {
        add(Some(elan));
        add(Some(&elan.join("bin")));
    }
    if let Some(receipt) = &plan.receipt {
        add(plan.binary.parent());
        add(plan.receipt_path.parent());
        for edit in &receipt.path_edits {
            if let PathEdit::Line { file, .. } | PathEdit::File(file) = edit
                && let Ok(target) = fs::canonicalize(file)
            {
                add(target.parent());
            }
        }
    }
    for (dir, _) in &plan.purge {
        add(dir.parent());
        add(Some(dir));
    }
    dirs.iter().try_for_each(|dir| writable(dir))
}

/// Tell if this process can make and remove files in `dir`. A directory
/// that does not exist has nothing to remove. On Windows the permissions of
/// a directory do not stop a removal in the same way, so zan does not check.
#[cfg(unix)]
fn writable(dir: &Path) -> Result<(), Error> {
    use rustix::fs::{Access, access};
    match access(dir, Access::WRITE_OK | Access::EXEC_OK) {
        Ok(()) => Ok(()),
        Err(e) if e == rustix::io::Errno::NOENT => Ok(()),
        Err(e) => Err(Error::io("write in", dir)(io::Error::from(e))),
    }
}

#[cfg(not(unix))]
#[allow(clippy::unnecessary_wraps)]
fn writable(_dir: &Path) -> Result<(), Error> {
    Ok(())
}

/// Remove what `plan` lists.
///
/// zan gives the names of elan back first, so that no kill leaves a machine
/// with neither elan nor zan. Then it removes the profile lines, and the
/// binary near the end, so that a failure leaves a zan that can run `zan self uninstall` again.
pub fn uninstall(plan: &Plan) -> Result<Removed, Error> {
    // A zan with no receipt can have no `$ZAN_HOME`. zan does not make the
    // directory only to hold the lock.
    let guard = if plan.receipt.is_some() || plan.home.is_dir() {
        Some(lock(&plan.home)?)
    } else {
        None
    };
    let mut removed = Removed::default();
    for elan in &plan.takeovers {
        if let Some(restored) = restore_locked(&plan.home, elan)? {
            removed.restored.push(restored);
        }
    }
    if let Some(receipt) = &plan.receipt {
        for edit in &receipt.path_edits {
            remove_edit(edit, &mut removed)?;
        }
    }
    let binary = plan.receipt.as_ref().map(|_| &plan.binary);
    for path in plan.proxies.iter().chain(binary) {
        if remove_file(path)? {
            removed.files.push(path.clone());
        }
    }
    if let Some(receipt) = &plan.receipt {
        // The installer makes the install directory. `remove_dir` keeps it
        // if it holds other files.
        let _ = fs::remove_dir(&receipt.install_dir);
        remove_file(&plan.receipt_path)?;
    }
    drop(guard);
    zan_fs::clean_file(plan.home.join(LOCK));
    for (dir, _) in &plan.purge {
        remove_tree(dir).map_err(Error::io("remove", dir))?;
        removed.purged.push(dir.clone());
    }
    // `$ZAN_HOME` holds only the receipt and the lock if the user did not
    // put more files in it. Remove it only if it is empty now.
    let _ = fs::remove_dir(&plan.home);
    Ok(removed)
}

/// Undo one change that the installer made to the shell profiles or to the
/// user `Path`.
fn remove_edit(edit: &PathEdit, removed: &mut Removed) -> Result<(), Error> {
    match edit {
        PathEdit::Line {
            file,
            line,
            created,
        } => {
            if remove_line(file, line, *created)? {
                removed.path_edits.push(file.clone());
            }
        }
        PathEdit::File(file) => match zan_fs::remove_file(file) {
            Ok(()) => {
                removed.path_edits.push(file.clone());
                // The `conf.d` directory of fish, if the installer made it.
                if let Some(parent) = file.parent() {
                    let _ = fs::remove_dir(parent);
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(Error::io("remove", file)(e)),
        },
        PathEdit::WindowsUserPath(dir) => match remove_user_path(dir) {
            Ok(true) => removed.path_edits.push(dir.clone()),
            Ok(false) => {}
            Err(message) => removed.warnings.push(format!(
                "cannot remove `{}` from the user Path: {message}",
                dir.display()
            )),
        },
    }
    Ok(())
}

/// Remove a file. Gives `false` if it did not exist.
///
/// Windows does not delete a running executable. zan renames it, so that
/// its name is free at once, and starts a `cmd` process that deletes it
/// after zan exits.
#[allow(
    clippy::disallowed_methods,
    reason = "zan cannot wait for the end of its own program"
)]
pub(crate) fn remove_file(path: &Path) -> Result<bool, Error> {
    match fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        #[cfg(windows)]
        Err(_) => {
            remove_later(path)?;
            Ok(true)
        }
        #[cfg(not(windows))]
        Err(e) => Err(Error::io("remove", path)(e)),
    }
}

#[cfg(windows)]
fn remove_later(path: &Path) -> Result<(), Error> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const DETACHED_PROCESS: u32 = 0x0000_0008;
    let mut aside = path.as_os_str().to_owned();
    aside.push(format!(".old-{}", std::process::id()));
    let aside = PathBuf::from(aside);
    // Another process can hold the file open for a short time, without
    // FILE_SHARE_DELETE: a virus scanner, or the agent of a CI host that
    // reads each program that starts. The rename then fails with a sharing
    // or lock violation (error 32 or 33). zan tries again for about two
    // seconds, because such a reader holds the file for less than 0.1 s.
    //
    // If the rename still fails, `cmd` deletes the file under its own name.
    // If the user installs zan again in the two seconds before `cmd` runs,
    // `cmd` deletes the new binary. `cmd` has no simple way to know the old
    // file: an installer can keep the size and the time of the old file,
    // and `fsutil file queryFileID` needs an administrator. This case needs
    // a reader that holds the file for two seconds and a new install at
    // the same time, so zan accepts it.
    let target = match zan_fs::rename(path, &aside) {
        Ok(()) => aside,
        Err(e) if matches!(e.raw_os_error(), Some(32 | 33)) => path.to_owned(),
        Err(e) => return Err(Error::io("rename", path)(e)),
    };
    std::process::Command::new("cmd")
        .raw_arg(format!(
            "/C ping -n 3 127.0.0.1 >NUL & del /F /Q \"{}\"",
            target.display()
        ))
        .creation_flags(CREATE_NO_WINDOW | DETACHED_PROCESS)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(Error::io("start cmd to remove", &target))?;
    Ok(())
}

/// Remove each line that is exactly `line` from the file. Gives `true` if
/// the file changed. zan follows a symlink, so a profile that a dotfile
/// manager links stays a link. If `created`, the installer made the file,
/// and zan removes it when it is empty after the change and is not a link.
/// The user can have an empty profile, so zan keeps every other file.
fn remove_line(file: &Path, line: &str, created: bool) -> Result<bool, Error> {
    let target = match fs::canonicalize(file) {
        Ok(target) => target,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(Error::io("read", file)(e)),
    };
    let data = fs::read(&target).map_err(Error::io("read", &target))?;
    let mut out = Vec::with_capacity(data.len());
    let mut found = false;
    for piece in data.split_inclusive(|&b| b == b'\n') {
        let body = piece.strip_suffix(b"\n").unwrap_or(piece);
        let body = body.strip_suffix(b"\r").unwrap_or(body);
        if body == line.as_bytes() {
            found = true;
        } else {
            out.extend_from_slice(piece);
        }
    }
    if !found {
        return Ok(false);
    }
    let is_link = fs::symlink_metadata(file).is_ok_and(|m| m.file_type().is_symlink());
    if out.is_empty() && created && !is_link {
        zan_fs::remove_file(file).map_err(Error::io("remove", file))?;
        return Ok(true);
    }
    #[allow(unused_mut)]
    let mut options = zan_fs::AtomicOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&target)
            .map_err(Error::io("read", &target))?
            .permissions()
            .mode();
        options = options.mode(mode & 0o7777);
    }
    let mut new = options.create(&target)?;
    new.write_all(&out).map_err(Error::io("write", &target))?;
    new.commit()?;
    Ok(true)
}

/// Remove `dir` from the `Path` of the Windows user. Gives `true` if the
/// value changed.
///
/// The script reads the value from the registry as it is. The .NET call
/// `[Environment]::GetEnvironmentVariable('Path', 'User')` expands an entry
/// such as `%USERPROFILE%\bin`, and writing that back would break the entry
/// when the variable changes. The value keeps its kind (`REG_EXPAND_SZ` or
/// `REG_SZ`). Removing a variable that does not exist then makes .NET tell
/// the other programs that the environment changed.
#[cfg(windows)]
fn remove_user_path(dir: &Path) -> Result<bool, String> {
    /// The exit code of the script when the `Path` does not have `dir`.
    const UNCHANGED: i32 = 10;
    const SCRIPT: &str = "$ErrorActionPreference = 'Stop'; \
        $d = $env:ZAN_PATH_DIR.TrimEnd('\\'); \
        $k = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey('Environment', $true); \
        if ($null -eq $k) { exit 10 }; \
        if (-not ($k.GetValueNames() -contains 'Path')) { exit 10 }; \
        $p = [string]$k.GetValue('Path', '', [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames); \
        $all = @($p -split ';'); \
        $keep = @($all | Where-Object { $_.TrimEnd('\\') -ne $d }); \
        if ($keep.Count -eq $all.Count) { exit 10 }; \
        $kind = $k.GetValueKind('Path'); \
        if ($kind -ne [Microsoft.Win32.RegistryValueKind]::String) { \
            $kind = [Microsoft.Win32.RegistryValueKind]::ExpandString }; \
        $k.SetValue('Path', ($keep -join ';'), $kind); \
        $k.Close(); \
        [Environment]::SetEnvironmentVariable('ZAN_UNINSTALL_UNUSED', $null, 'User'); \
        exit 0";
    let output = std::process::Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", SCRIPT])
        .env("ZAN_PATH_DIR", dir)
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|e| e.to_string())?;
    match output.status.code() {
        Some(0) => Ok(true),
        Some(UNCHANGED) => Ok(false),
        _ => Err(String::from_utf8_lossy(&output.stderr).trim().to_owned()),
    }
}

/// On other systems there is no user `Path` to change.
#[cfg(not(windows))]
#[allow(clippy::unnecessary_wraps)]
fn remove_user_path(_dir: &Path) -> Result<bool, String> {
    Ok(false)
}

/// The files that a size count has seen. The store links each file of a
/// toolchain into its tree, so the same data has two or more names. On
/// macOS the programs and libraries are clones, which share the data too.
/// On Windows each name counts.
#[derive(Debug, Default)]
#[cfg_attr(not(unix), allow(dead_code))]
struct Seen(std::collections::HashSet<(bool, u64, u64)>);

impl Seen {
    /// Gives `true` the first time it sees the data of `path`. A clone
    /// group counts by its clone id, and other files by their inode.
    #[cfg(unix)]
    fn first(&mut self, path: &Path, meta: &fs::Metadata) -> bool {
        use std::os::unix::fs::MetadataExt;
        if may_be_clone(path, meta)
            && let Some(group) = zan_fs::clone_group(path)
        {
            return self.0.insert((true, meta.dev(), group.id));
        }
        meta.nlink() < 2 || self.0.insert((false, meta.dev(), meta.ino()))
    }

    #[cfg(not(unix))]
    #[allow(clippy::unused_self)]
    fn first(&mut self, _path: &Path, _meta: &fs::Metadata) -> bool {
        true
    }
}

/// Whether `path` can be a clone that zan made: on macOS, a program or a
/// library, or a store object with one name.
#[cfg(unix)]
fn may_be_clone(path: &Path, meta: &fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    if !cfg!(target_os = "macos") {
        return false;
    }
    let object = meta.nlink() == 1
        && path
            .parent()
            .and_then(Path::parent)
            .and_then(Path::file_name)
            .is_some_and(|n| n == "objects-v1");
    object
        || path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| zan_fs::loaded_by_dyld(n, meta.mode() & 0o111 != 0))
}

/// The total size of the files in `path`. zan does not follow symlinks, and
/// it counts a file with more than one name once.
fn dir_size(path: &Path, seen: &mut Seen) -> u64 {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return 0;
    };
    if !meta.is_dir() {
        return if seen.first(path, &meta) {
            meta.len()
        } else {
            0
        };
    }
    let Ok(entries) = fs::read_dir(path) else {
        return 0;
    };
    entries
        .flatten()
        .map(|entry| dir_size(&entry.path(), seen))
        .sum()
}

#[allow(
    clippy::disallowed_methods,
    reason = "a read-only file fails first, and then zan makes it writable"
)]
fn remove_tree(path: &Path) -> io::Result<()> {
    match fs::remove_dir_all(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) if cfg!(windows) => {
            make_writable(path)?;
            zan_fs::remove_dir_all(path).map_err(|_| e)
        }
        Err(e) => Err(e),
    }
}

fn make_writable(path: &Path) -> io::Result<()> {
    let meta = fs::symlink_metadata(path)?;
    if meta.is_dir() {
        for entry in fs::read_dir(path)? {
            make_writable(&entry?.path())?;
        }
    }
    let mut permissions = meta.permissions();
    if permissions.readonly() && !meta.file_type().is_symlink() {
        #[allow(clippy::permissions_set_readonly_false)]
        permissions.set_readonly(false);
        fs::set_permissions(path, permissions)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn removes_only_the_line() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join(".profile");
        fs::write(&file, "a\r\nexport X # zan\nb\nexport X # zan").unwrap();
        assert!(remove_line(&file, "export X # zan", true).unwrap());
        assert_eq!(fs::read_to_string(&file).unwrap(), "a\r\nb\n");
        assert!(!remove_line(&file, "export X # zan", true).unwrap());
        assert!(!remove_line(&tmp.path().join("missing"), "x", true).unwrap());
    }

    #[cfg(unix)]
    #[test]
    fn keeps_mode_and_symlink() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let real = tmp.path().join("dotfiles-profile");
        fs::write(&real, "keep\nline\n").unwrap();
        fs::set_permissions(&real, fs::Permissions::from_mode(0o600)).unwrap();
        let link = tmp.path().join(".profile");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert!(remove_line(&link, "line", true).unwrap());
        assert!(
            fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(fs::read_to_string(&real).unwrap(), "keep\n");
        let mode = fs::metadata(&real).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[test]
    fn sizes() {
        let tmp = tempfile::tempdir().unwrap();
        fs::create_dir_all(tmp.path().join("a/b")).unwrap();
        fs::write(tmp.path().join("a/x"), [0; 10]).unwrap();
        fs::write(tmp.path().join("a/b/y"), [0; 5]).unwrap();
        assert_eq!(dir_size(tmp.path(), &mut Seen::default()), 15);
        assert_eq!(
            dir_size(&tmp.path().join("missing"), &mut Seen::default()),
            0
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_hard_link_counts_once() {
        let tmp = tempfile::tempdir().unwrap();
        fs::create_dir_all(tmp.path().join("objects")).unwrap();
        fs::create_dir_all(tmp.path().join("tree")).unwrap();
        fs::write(tmp.path().join("objects/a"), [0; 10]).unwrap();
        fs::hard_link(tmp.path().join("objects/a"), tmp.path().join("tree/a")).unwrap();
        let mut seen = Seen::default();
        assert_eq!(dir_size(tmp.path(), &mut seen), 10);
        // A second directory with the same file adds nothing.
        assert_eq!(dir_size(&tmp.path().join("tree"), &mut seen), 0);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_clone_counts_once() {
        let tmp = tempfile::tempdir().unwrap();
        let object = tmp.path().join("objects-v1/ab/ab12");
        let lib = tmp.path().join("toolchains-v1/t/lib/libLake_shared.dylib");
        fs::create_dir_all(object.parent().unwrap()).unwrap();
        fs::create_dir_all(lib.parent().unwrap()).unwrap();
        fs::write(&object, [7; 10]).unwrap();
        zan_fs::LinkMode::Clone.link(&object, &lib).unwrap();
        let mut seen = Seen::default();
        assert_eq!(dir_size(tmp.path(), &mut seen), 10);
        assert_eq!(dir_size(&tmp.path().join("toolchains-v1"), &mut seen), 0);
    }

    #[test]
    fn an_empty_profile_is_removed_if_the_installer_made_it() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join(".profile");
        fs::write(&file, "export X # zan\n").unwrap();
        assert!(remove_line(&file, "export X # zan", true).unwrap());
        assert!(!file.exists());
    }

    #[test]
    fn an_empty_profile_of_the_user_stays() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join(".bashrc");
        fs::write(&file, "export X # zan\n").unwrap();
        assert!(remove_line(&file, "export X # zan", false).unwrap());
        assert_eq!(fs::read(&file).unwrap(), b"");
    }
}
