//! The install receipt.
//!
//! The installers write `$ZAN_HOME/receipt.json` when they install zan.
//! The receipt names the installed files and the changes to shell profiles,
//! so that `zan self update` knows what to replace and `zan self uninstall`
//! knows what to remove. A package manager writes no receipt, and then zan
//! leaves updates and removal to the package manager.
//!
//! ```json
//! {
//!   "schema": 1,
//!   "installer": "install.sh",
//!   "version": "0.1.0",
//!   "target": "x86_64-unknown-linux-gnu",
//!   "install_dir": "/home/me/.local/bin",
//!   "binary": "zan",
//!   "proxies": ["zanx", "lean", "lake"],
//!   "download_url": "https://github.com/tamnd/zan/releases/download",
//!   "path_edits": [
//!     { "kind": "line", "file": "/home/me/.profile", "line": "export PATH=...", "created": true },
//!     { "kind": "line", "file": "/home/me/.bashrc", "line": "export PATH=..." },
//!     { "kind": "file", "file": "/home/me/.config/fish/conf.d/zan.fish" },
//!     { "kind": "windows_user_path", "dir": "C:\\Users\\me\\.local\\bin" }
//!   ]
//! }
//! ```

use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};

use crate::Error;

/// The file name of the receipt in `$ZAN_HOME`.
pub const RECEIPT: &str = "receipt.json";

/// The schema version of the receipt that this zan writes and reads.
pub const SCHEMA: u64 = 1;

/// The proxies that the installers make, in this order.
pub const DEFAULT_PROXIES: [&str; 8] = [
    "zanx",
    "lean",
    "lake",
    "leanc",
    "leanmake",
    "leanchecker",
    "lean-beam",
    "lean-beam-mcp",
];

/// The proxy with the commands of elan, for VS Code and other programs that
/// run `elan`. zan makes it only if [`find_elan`](crate::find_elan) finds
/// no elan, so it is not in [`DEFAULT_PROXIES`].
pub const ELAN_PROXY: &str = "elan";

/// Find `$ZAN_HOME`, the data directory of zan.
///
/// The order is `ZAN_HOME`, then `%APPDATA%\zan\data` on Windows, and
/// `$XDG_DATA_HOME/zan` or `~/.local/share/zan` on other systems. `lookup`
/// reads an environment variable, for example `std::env::var_os`.
pub fn zan_home(lookup: impl Fn(&str) -> Option<OsString>) -> Result<PathBuf, Error> {
    let var = |name: &str| lookup(name).filter(|v| !v.is_empty()).map(PathBuf::from);
    if let Some(dir) = var("ZAN_HOME") {
        return Ok(dir);
    }
    if cfg!(windows) {
        return var("APPDATA")
            .map(|d| d.join("zan").join("data"))
            .ok_or(Error::NoHome("APPDATA"));
    }
    if let Some(dir) = var("XDG_DATA_HOME").filter(|d| d.is_absolute()) {
        return Ok(dir.join("zan"));
    }
    var("HOME")
        .map(|h| h.join(".local").join("share").join("zan"))
        .ok_or(Error::NoHome("HOME"))
}

/// A change that the installer made so that the shell finds zan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PathEdit {
    /// The installer added this line to a shell profile.
    Line {
        /// The profile, for example `~/.profile`.
        file: PathBuf,
        /// The line, without the line ending.
        line: String,
        /// The installer made the profile for this line. Only then does
        /// `zan self uninstall` remove the profile when it is empty
        /// without the line. A receipt without `created` keeps the file.
        created: bool,
    },
    /// The installer made this file, for example `conf.d/zan.fish`.
    File(PathBuf),
    /// The installer added this directory to the `Path` of the Windows user.
    WindowsUserPath(PathBuf),
}

/// The install receipt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Receipt {
    /// The program that wrote the receipt, for example `install.sh`.
    pub installer: String,
    /// The installed version of zan.
    pub version: String,
    /// The target triple of the installed binary.
    pub target: String,
    /// The directory of the binary and the proxies.
    pub install_dir: PathBuf,
    /// The file name of the binary, `zan` or `zan.exe`.
    pub binary: String,
    /// The file names of the proxies, without `.exe`.
    pub proxies: Vec<String>,
    /// The URL with one directory for each release tag, if the install did
    /// not use GitHub.
    pub download_url: Option<String>,
    /// The changes to shell profiles and to the Windows `Path`.
    pub path_edits: Vec<PathEdit>,
}

impl Receipt {
    /// The path of the binary.
    pub fn binary_path(&self) -> PathBuf {
        self.install_dir.join(&self.binary)
    }

    /// The path of a proxy. On Windows the file has the `.exe` suffix.
    pub fn proxy_path(&self, name: &str) -> PathBuf {
        let file = if crate::ends_with(&self.binary, ".exe") {
            format!("{name}.exe")
        } else {
            name.to_owned()
        };
        self.install_dir.join(file)
    }

    /// Tell if `exe` is a proxy of this installation and is zan. On Windows
    /// `elan self update` runs as `elan.exe`, and a hard link there has a
    /// different canonical path from `zan.exe`.
    pub(crate) fn has_proxy(&self, exe: &Path) -> bool {
        self.proxies
            .iter()
            .any(|name| crate::same_file(&self.proxy_path(name), exe))
            && crate::is_zan_binary(exe)
    }

    /// Read the receipt. Gives `None` if the file does not exist.
    pub fn load(path: &Path) -> Result<Option<Self>, Error> {
        let text = match fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(Error::io("read", path)(e)),
        };
        Self::parse(&text)
            .map(Some)
            .map_err(|message| Error::Receipt {
                path: path.to_owned(),
                message,
            })
    }

    /// Parse the text of a receipt.
    pub fn parse(text: &str) -> Result<Self, String> {
        // Windows PowerShell 5 can write a byte order mark.
        let text = text.strip_prefix('\u{feff}').unwrap_or(text);
        let value: Value = serde_json::from_str(text).map_err(|e| e.to_string())?;
        let object = value.as_object().ok_or("it is not a JSON object")?;
        let schema = object.get("schema").and_then(Value::as_u64).unwrap_or(0);
        if schema != SCHEMA {
            return Err(format!(
                "it has schema {schema}, and this zan reads schema {SCHEMA}"
            ));
        }
        let text = |key: &str| -> Result<String, String> {
            object
                .get(key)
                .and_then(Value::as_str)
                .map(str::to_owned)
                .ok_or_else(|| format!("`{key}` is not a string"))
        };
        let binary = text("binary")?;
        if binary.contains(['/', '\\']) || binary.is_empty() {
            return Err(format!("`binary` is `{binary}`, which is not a file name"));
        }
        let install_dir = PathBuf::from(text("install_dir")?);
        if !install_dir.is_absolute() {
            return Err("`install_dir` is not an absolute path".into());
        }
        let proxies = match object.get("proxies") {
            None => Vec::new(),
            Some(Value::Array(items)) => items
                .iter()
                .map(|item| match item.as_str() {
                    Some(name)
                        if !name.is_empty()
                            && !name.contains(['/', '\\'])
                            && name != "."
                            && name != ".." =>
                    {
                        Ok(name.to_owned())
                    }
                    _ => Err(format!("`proxies` has {item}, which is not a file name")),
                })
                .collect::<Result<_, _>>()?,
            Some(_) => return Err("`proxies` is not a list".into()),
        };
        let path_edits = match object.get("path_edits") {
            None => Vec::new(),
            Some(Value::Array(items)) => items.iter().map(parse_edit).collect::<Result<_, _>>()?,
            Some(_) => return Err("`path_edits` is not a list".into()),
        };
        Ok(Self {
            installer: text("installer").unwrap_or_default(),
            version: text("version")?,
            target: text("target")?,
            install_dir,
            binary,
            proxies,
            download_url: object
                .get("download_url")
                .and_then(Value::as_str)
                .filter(|url| !url.is_empty())
                .map(str::to_owned),
            path_edits,
        })
    }

    /// The receipt as JSON text with a final line ending.
    pub fn to_json(&self) -> String {
        let edits: Vec<Value> = self
            .path_edits
            .iter()
            .map(|edit| match edit {
                PathEdit::Line {
                    file,
                    line,
                    created,
                } => {
                    let mut edit = json!({ "kind": "line", "file": lossy(file), "line": line });
                    if *created {
                        edit["created"] = true.into();
                    }
                    edit
                }
                PathEdit::File(file) => json!({ "kind": "file", "file": lossy(file) }),
                PathEdit::WindowsUserPath(dir) => {
                    json!({ "kind": "windows_user_path", "dir": lossy(dir) })
                }
            })
            .collect();
        let mut object = Map::new();
        object.insert("schema".into(), SCHEMA.into());
        object.insert("installer".into(), self.installer.clone().into());
        object.insert("version".into(), self.version.clone().into());
        object.insert("target".into(), self.target.clone().into());
        object.insert("install_dir".into(), lossy(&self.install_dir).into());
        object.insert("binary".into(), self.binary.clone().into());
        object.insert("proxies".into(), self.proxies.clone().into());
        if let Some(url) = &self.download_url {
            object.insert("download_url".into(), url.clone().into());
        }
        object.insert("path_edits".into(), edits.into());
        let mut text = serde_json::to_string_pretty(&Value::Object(object))
            .expect("a JSON value always serializes");
        text.push('\n');
        text
    }

    /// Write the receipt atomically.
    pub fn save(&self, path: &Path) -> Result<(), Error> {
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir).map_err(Error::io("create directory", dir))?;
        }
        Ok(zan_fs::write_atomic(path, self.to_json().as_bytes())?)
    }
}

fn lossy(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn parse_edit(item: &Value) -> Result<PathEdit, String> {
    let get = |key: &str| item.get(key).and_then(Value::as_str);
    let path = |key: &str| -> Result<PathBuf, String> {
        get(key)
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .ok_or_else(|| format!("a path edit has no absolute `{key}`"))
    };
    match get("kind") {
        Some("line") => Ok(PathEdit::Line {
            file: path("file")?,
            line: get("line")
                .filter(|line| !line.trim().is_empty() && !line.contains(['\n', '\r']))
                .ok_or("a `line` edit has no line")?
                .to_owned(),
            created: item.get("created").and_then(Value::as_bool) == Some(true),
        }),
        Some("file") => Ok(PathEdit::File(path("file")?)),
        Some("windows_user_path") => Ok(PathEdit::WindowsUserPath(path("dir")?)),
        _ => Err(format!("a path edit has an unknown kind: {item}")),
    }
}

/// A package manager that installs zan without a receipt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Manager {
    /// Homebrew.
    Homebrew,
    /// `cargo install`.
    Cargo,
    /// pipx.
    Pipx,
    /// `uv tool install`.
    UvTool,
    /// Scoop.
    Scoop,
    /// `winget`.
    Winget,
}

impl Manager {
    /// Guess the package manager from the path of the executable.
    ///
    /// `cargo install --root <dir>` and `cargo binstall` put the binary in
    /// `<dir>/bin` and list it in `<dir>/.crates.toml`, so zan reads that
    /// file too.
    pub fn detect(exe: &Path) -> Option<Self> {
        let path = exe.to_string_lossy().replace('\\', "/").to_lowercase();
        let has = |part: &str| path.contains(part);
        if has("/cellar/") || has("/homebrew/") || has("/linuxbrew/") {
            Some(Self::Homebrew)
        } else if has("/.cargo/bin/") || cargo_lists_zan(exe) {
            Some(Self::Cargo)
        } else if has("/pipx/") {
            Some(Self::Pipx)
        } else if has("/uv/tools/") {
            Some(Self::UvTool)
        } else if has("/scoop/") {
            Some(Self::Scoop)
        } else if has("/winget/") {
            Some(Self::Winget)
        } else {
            None
        }
    }

    /// Tell if the package manager owns the directory of the binary, so
    /// that `zan self install` must not write in it. The packages of
    /// Homebrew, Scoop and `WinGet` make the proxies. `cargo install` gives
    /// only the binary, in a directory that the user owns.
    pub fn owns_bin_dir(self) -> bool {
        !matches!(self, Self::Cargo)
    }

    /// The name of the package manager.
    pub fn name(self) -> &'static str {
        match self {
            Self::Homebrew => "Homebrew",
            Self::Cargo => "`cargo install`",
            Self::Pipx => "pipx",
            Self::UvTool => "`uv tool install`",
            Self::Scoop => "Scoop",
            Self::Winget => "WinGet",
        }
    }

    /// The command that updates zan.
    pub fn update_command(self) -> &'static str {
        match self {
            Self::Homebrew => "brew upgrade zan",
            Self::Cargo => "cargo install --locked zan",
            Self::Pipx => "pipx upgrade zan",
            Self::UvTool => "uv tool upgrade zan",
            Self::Scoop => "scoop update zan",
            Self::Winget => "winget upgrade tamnd.zan",
        }
    }

    /// The command that removes zan.
    pub fn uninstall_command(self) -> &'static str {
        match self {
            Self::Homebrew => "brew uninstall zan",
            Self::Cargo => "cargo uninstall zan",
            Self::Pipx => "pipx uninstall zan",
            Self::UvTool => "uv tool uninstall zan",
            Self::Scoop => "scoop uninstall zan",
            Self::Winget => "winget uninstall tamnd.zan",
        }
    }
}

/// Tell if the install root of cargo above `exe` lists the package `zan`.
/// The root is the parent of the directory of the binary.
fn cargo_lists_zan(exe: &Path) -> bool {
    let Some(root) = exe.parent().and_then(Path::parent) else {
        return false;
    };
    [".crates.toml", ".crates2.json"]
        .iter()
        .any(|file| fs::read_to_string(root.join(file)).is_ok_and(|text| text.contains("\"zan ")))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lookup<'a>(vars: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<OsString> + 'a {
        move |name| {
            vars.iter()
                .find(|(k, _)| *k == name)
                .map(|(_, v)| OsString::from(v))
        }
    }

    #[test]
    fn home() {
        let dir = zan_home(lookup(&[("ZAN_HOME", "/z"), ("HOME", "/h")])).unwrap();
        assert_eq!(dir, PathBuf::from("/z"));
        if cfg!(unix) {
            let dir = zan_home(lookup(&[("HOME", "/h")])).unwrap();
            assert_eq!(dir, PathBuf::from("/h/.local/share/zan"));
            let dir = zan_home(lookup(&[("HOME", "/h"), ("XDG_DATA_HOME", "/d")])).unwrap();
            assert_eq!(dir, PathBuf::from("/d/zan"));
            let dir = zan_home(lookup(&[("HOME", "/h"), ("XDG_DATA_HOME", "d")])).unwrap();
            assert_eq!(dir, PathBuf::from("/h/.local/share/zan"));
            assert!(matches!(zan_home(lookup(&[])), Err(Error::NoHome("HOME"))));
        }
    }

    fn sample() -> Receipt {
        let root = if cfg!(windows) { "C:\\u" } else { "/u" };
        let root = PathBuf::from(root);
        Receipt {
            installer: "install.sh".into(),
            version: "0.1.0".into(),
            target: "x86_64-unknown-linux-gnu".into(),
            install_dir: root.join("bin"),
            binary: "zan".into(),
            proxies: vec!["lean".into(), "lake".into()],
            download_url: Some("https://mirror.example/zan".into()),
            path_edits: vec![
                PathEdit::Line {
                    file: root.join(".profile"),
                    line: "export PATH=\"/u/bin:$PATH\" # zan".into(),
                    created: true,
                },
                PathEdit::Line {
                    file: root.join(".bashrc"),
                    line: "export PATH=\"/u/bin:$PATH\" # zan".into(),
                    created: false,
                },
                PathEdit::File(root.join("zan.fish")),
                PathEdit::WindowsUserPath(root.join("bin")),
            ],
        }
    }

    #[test]
    fn round_trip() {
        let receipt = sample();
        let text = receipt.to_json();
        assert!(text.ends_with("}\n"));
        assert_eq!(Receipt::parse(&text).unwrap(), receipt);
        assert_eq!(receipt.proxy_path("lean"), receipt.install_dir.join("lean"));
    }

    // zan 0.0.3 and older wrote no `created`. Such an edit keeps the file.
    #[test]
    fn an_edit_without_created_keeps_the_file() {
        let text = sample().to_json();
        assert_eq!(text.matches("\"created\": true").count(), 1, "{text}");
        let old = text.replace(",\n      \"created\": true", "");
        assert!(!old.contains("created"), "{old}");
        let receipt = Receipt::parse(&old).unwrap();
        assert!(matches!(
            receipt.path_edits[0],
            PathEdit::Line { created: false, .. }
        ));
    }

    #[test]
    fn rejects_bad_receipts() {
        let good = sample().to_json();
        let cases = [
            ("\"schema\": 1", "\"schema\": 2", "schema 2"),
            (
                "\"binary\": \"zan\"",
                "\"binary\": \"../zan\"",
                "not a file name",
            ),
            ("\"lean\"", "\"../lean\"", "not a file name"),
            ("\"kind\": \"file\"", "\"kind\": \"rm\"", "unknown kind"),
        ];
        for (from, to, want) in cases {
            let text = good.replace(from, to);
            let err = Receipt::parse(&text).unwrap_err();
            assert!(err.contains(want), "{err}");
        }
        assert!(Receipt::parse("[]").is_err());
    }

    #[test]
    fn load_missing_is_none() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(RECEIPT);
        assert_eq!(Receipt::load(&path).unwrap(), None);
        let receipt = sample();
        receipt.save(&path).unwrap();
        assert_eq!(Receipt::load(&path).unwrap(), Some(receipt));
        fs::write(&path, "{").unwrap();
        assert!(matches!(Receipt::load(&path), Err(Error::Receipt { .. })));
    }

    #[test]
    fn managers() {
        let cases = [
            (
                "/opt/homebrew/Cellar/zan/0.1.0/bin/zan",
                Some(Manager::Homebrew),
            ),
            ("/home/me/.cargo/bin/zan", Some(Manager::Cargo)),
            (
                "/home/me/.local/share/pipx/venvs/zan/bin/zan",
                Some(Manager::Pipx),
            ),
            (
                "/home/me/.local/share/uv/tools/zan/bin/zan",
                Some(Manager::UvTool),
            ),
            (
                "C:\\Users\\me\\scoop\\apps\\zan\\current\\zan.exe",
                Some(Manager::Scoop),
            ),
            ("/home/me/.local/bin/zan", None),
        ];
        for (path, want) in cases {
            assert_eq!(Manager::detect(Path::new(path)), want, "{path}");
        }
    }

    #[test]
    fn cargo_install_root() {
        let tmp = tempfile::tempdir().unwrap();
        let exe = tmp.path().join("bin").join("zan");
        assert_eq!(Manager::detect(&exe), None);
        fs::write(
            tmp.path().join(".crates.toml"),
            "[v1]\n\"zan 0.0.3 (registry+https://github.com/rust-lang/crates.io-index)\" = [\"zan\"]\n",
        )
        .unwrap();
        assert_eq!(Manager::detect(&exe), Some(Manager::Cargo));
        fs::write(
            tmp.path().join(".crates.toml"),
            "[v1]\n\"zanzibar 1.0.0\" = []\n",
        )
        .unwrap();
        assert_eq!(Manager::detect(&exe), None);
        assert!(!Manager::Cargo.owns_bin_dir());
        assert!(Manager::Homebrew.owns_bin_dir());
    }
}
