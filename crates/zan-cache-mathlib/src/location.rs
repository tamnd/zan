//! Where the Mathlib cache files are on the network.
//!
//! The rules are those of `Cache/Requests.lean` and `Cache/Location.lean`
//! in Mathlib. The canonical repository reads from the `master` container
//! at `https://cache.mathlib.org/mathlib4-master/f/<hash>.ltar`. A fork
//! reads from `master` first and then from the `forks` container, under
//! its repository and the commit of its checkout.
//!
//! Mathlib v4.25.0-rc2 to v4.31.x read from Azure, at
//! `https://lakecache.blob.core.windows.net/mathlib4/f/<hash>.ltar`, and a
//! fork reads `f/<repo>/<hash>.ltar` after that. `cache.mathlib.org` does
//! not have all of their files. For a checkout whose `Cache/Requests.lean`
//! names that URL, zan reads Azure after the other locations (see
//! [`Settings::locations_for`]).

use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};

use crate::error::Error;

/// The canonical Mathlib repository on GitHub.
pub const CANONICAL_REPO: &str = "leanprover-community/mathlib4";

/// The cache server that Mathlib uses when no variable changes it.
pub const DEFAULT_BASE_URL: &str = "https://cache.mathlib.org";

/// The cache server of Mathlib v4.25.0-rc2 to v4.31.x, in their
/// `Cache/Requests.lean`.
pub const AZURE_URL: &str = "https://lakecache.blob.core.windows.net/mathlib4";

/// The file of the checkout that has the URL of the cache server, relative
/// to the Mathlib package.
pub const REQUESTS_FILE: &str = "Cache/Requests.lean";

/// The number of parallel downloads when `MATHLIB_CACHE_PARALLEL_MAX` is
/// not set. This is the default of `curl --parallel-max`.
pub const DEFAULT_PARALLEL: usize = 50;

/// A storage container of the Mathlib cache.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Container {
    /// Files that CI built from the canonical repository.
    Master,
    /// Files that CI built from forks, one directory for each repository
    /// and commit.
    Forks,
}

impl Container {
    /// The name of the container, as `--cache-from` writes it.
    pub fn name(self) -> &'static str {
        match self {
            Container::Master => "master",
            Container::Forks => "forks",
        }
    }

    /// Parse a container name. Case does not matter.
    pub fn parse(text: &str) -> Option<Container> {
        match text.trim().to_ascii_lowercase().as_str() {
            "master" => Some(Container::Master),
            "forks" => Some(Container::Forks),
            _ => None,
        }
    }

    /// Parse a list such as `master,forks`.
    pub fn parse_list(text: &str) -> Option<Vec<Container>> {
        text.split(',').map(Container::parse).collect()
    }
}

/// One place that can have cache files.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Location {
    root: String,
    label: String,
    files_dir: String,
}

impl Location {
    fn new(root: &str, label: &str, scope: Option<(&str, Option<&str>)>) -> Self {
        let files_dir = match scope {
            None => "f".to_owned(),
            Some((repo, None)) => format!("f/{}", repo.to_lowercase()),
            Some((repo, Some(sha))) => format!("f/{}/{sha}", repo.to_lowercase()),
        };
        Location {
            root: root.to_owned(),
            label: label.to_owned(),
            files_dir,
        }
    }

    /// The root URL of the location, without a `/` at the end.
    pub fn root(&self) -> &str {
        &self.root
    }

    /// A short name for messages, such as `master`.
    pub fn label(&self) -> &str {
        &self.label
    }

    /// A location on the Azure server ([`AZURE_URL`]). A fork has its
    /// files under its repository, with the case of the remote, as
    /// `mkFileURL` of Mathlib makes the URL.
    fn azure(repo: Option<&str>) -> Self {
        Location {
            root: AZURE_URL.to_owned(),
            label: "azure".to_owned(),
            files_dir: repo.map_or_else(|| "f".to_owned(), |repo| format!("f/{repo}")),
        }
    }

    /// The URL of the cache file with this name.
    pub fn file_url(&self, file_name: &str) -> String {
        format!("{}/{}/{file_name}", self.root, self.files_dir)
    }
}

/// The settings that come from environment variables.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settings {
    /// `MATHLIB_CACHE_GET_URL`: one URL that replaces every container.
    pub get_url: Option<String>,
    /// `MATHLIB_CACHE_BASE_URL`, or [`DEFAULT_BASE_URL`].
    pub base_url: String,
    /// `MATHLIB_CACHE_FROM`: the containers to read, in order.
    pub cache_from: Option<Vec<Container>>,
    /// `MATHLIB_CACHE_REPO_SCOPE`: the commit to read in a fork.
    pub scope: Option<String>,
    /// `MATHLIB_CACHE_PARALLEL_MAX`, or [`DEFAULT_PARALLEL`].
    pub parallel: usize,
    /// `USE_FRO_CACHE` (Mathlib v4.25 and v4.26) or
    /// `MATHLIB_CACHE_USE_CLOUDFLARE` (v4.27 and later) is `1` or `true`.
    /// Mathlib then does not read Azure, and zan does not either.
    pub cloudflare: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            get_url: None,
            base_url: DEFAULT_BASE_URL.to_owned(),
            cache_from: None,
            scope: None,
            parallel: DEFAULT_PARALLEL,
            cloudflare: false,
        }
    }
}

impl Settings {
    /// Read the settings with `lookup`, which gives the value of an
    /// environment variable. An empty value counts as not set.
    ///
    /// A bad `MATHLIB_CACHE_FROM` or `MATHLIB_CACHE_PARALLEL_MAX` gives a
    /// warning in the second value, and zan ignores it, as Mathlib does. A
    /// bad `MATHLIB_CACHE_REPO_SCOPE` is an error.
    ///
    /// An `http://` URL in `MATHLIB_CACHE_GET_URL` or
    /// `MATHLIB_CACHE_BASE_URL` is an error unless its host is this
    /// computer. Mathlib takes any `http://` URL, but `.ltar` files have no
    /// hash that zan could check, so over a network anyone on the way could
    /// change them.
    pub fn from_lookup(
        lookup: impl Fn(&str) -> Option<String>,
    ) -> Result<(Settings, Vec<String>), Error> {
        let get = |name: &str| lookup(name).filter(|v| !v.trim().is_empty());
        let mut warnings = Vec::new();
        let url = |name: &'static str| match get(name) {
            Some(value) if is_remote_http(&value) => Err(Error::Setting {
                name,
                value: zan_http::redact_url(value.trim()),
                expected: "an https:// URL. zan takes http:// only for this computer \
                    (localhost, 127.0.0.1 or ::1), because .ltar files have no hash that \
                    zan could check",
            }),
            value => Ok(value.map(|v| normalize_url(&v))),
        };
        let mut settings = Settings {
            get_url: url("MATHLIB_CACHE_GET_URL")?,
            ..Settings::default()
        };
        if let Some(url) = url("MATHLIB_CACHE_BASE_URL")? {
            settings.base_url = url;
        }
        if let Some(list) = get("MATHLIB_CACHE_FROM") {
            match Container::parse_list(&list) {
                Some(containers) => settings.cache_from = Some(containers),
                None => warnings.push(format!(
                    "ignoring MATHLIB_CACHE_FROM={list} (unrecognized container name). \
                     Known containers: master, forks."
                )),
            }
        }
        if let Some(scope) = lookup("MATHLIB_CACHE_REPO_SCOPE").filter(|v| !v.is_empty()) {
            if !is_valid_scope(&scope) {
                return Err(Error::Setting {
                    name: "MATHLIB_CACHE_REPO_SCOPE",
                    value: scope,
                    expected: "a commit hash of 1 to 64 hex digits",
                });
            }
            settings.scope = Some(scope);
        }
        if let Some(value) = get("MATHLIB_CACHE_PARALLEL_MAX") {
            match value.trim().parse::<usize>() {
                Ok(n) if n > 0 => settings.parallel = n,
                _ => warnings.push(format!(
                    "ignoring MATHLIB_CACHE_PARALLEL_MAX={value} (expected a number)."
                )),
            }
        }
        settings.cloudflare = ["USE_FRO_CACHE", "MATHLIB_CACHE_USE_CLOUDFLARE"]
            .iter()
            .any(|name| matches!(lookup(name).as_deref(), Some("1" | "true")));
        Ok((settings, warnings))
    }

    /// The locations to read for `repo`, most trusted first.
    ///
    /// `head` gives the commit of the Mathlib checkout. zan calls it only
    /// if the `forks` container is in the list and no scope is set.
    pub fn locations(&self, repo: &str, head: impl FnOnce() -> Option<String>) -> Vec<Location> {
        let canonical = repo.to_lowercase() == CANONICAL_REPO;
        if let Some(url) = &self.get_url {
            let scope = (!canonical).then_some((repo, self.scope.as_deref()));
            return vec![Location::new(url, "MATHLIB_CACHE_GET_URL", scope)];
        }
        let containers = self.cache_from.clone().unwrap_or_else(|| {
            if repo == CANONICAL_REPO {
                vec![Container::Master]
            } else {
                vec![Container::Master, Container::Forks]
            }
        });
        let mut head = Some(head);
        let mut head_sha: Option<String> = None;
        containers
            .into_iter()
            .map(|container| {
                let root = format!("{}/mathlib4-{}", self.base_url, container.name());
                match container {
                    Container::Master => Location::new(&root, container.name(), None),
                    Container::Forks => {
                        let sha = if let Some(scope) = &self.scope {
                            Some(scope.clone())
                        } else {
                            if let Some(head) = head.take() {
                                head_sha = head();
                            }
                            head_sha.clone()
                        };
                        Location::new(&root, container.name(), Some((repo, sha.as_deref())))
                    }
                }
            })
            .collect()
    }
}

impl Settings {
    /// [`Settings::locations`], then the Azure server if the Mathlib
    /// checkout in `mathlib` reads from it, and zan may ask it. The
    /// canonical files come first, then those of the fork, as in
    /// `getFiles` of Mathlib.
    ///
    /// zan may ask Azure when no variable changes the server and `network`
    /// lets it: see [`may_ask_azure`]. The URL is always [`AZURE_URL`].
    /// zan never takes a URL from the checkout.
    pub fn locations_for(
        &self,
        repo: &str,
        mathlib: &Path,
        network: &zan_http::Config,
        head: impl FnOnce() -> Option<String>,
    ) -> Vec<Location> {
        let mut locations = self.locations(repo, head);
        let default = self.get_url.is_none()
            && self.cache_from.is_none()
            && self.base_url == DEFAULT_BASE_URL
            && !self.cloudflare;
        if default && may_ask_azure(network) && reads_azure(mathlib) {
            locations.push(Location::azure(None));
            if repo.to_lowercase() != CANONICAL_REPO {
                locations.push(Location::azure(Some(repo)));
            }
        }
        locations
    }
}

/// Whether zan may ask [`AZURE_URL`] with a client of this `network`
/// configuration. An offline zan may not. With mirrors, zan asks Azure
/// only if one of them is for Azure: a mirror for `cache.mathlib.org` has
/// only the files of that server, and a user with mirrors does not want
/// zan to go to other servers.
pub fn may_ask_azure(network: &zan_http::Config) -> bool {
    !network.offline && (network.mirrors.is_empty() || network.mirrors.find(AZURE_URL).is_some())
}

/// The code that sets the URL of the cache server to [`AZURE_URL`] when no
/// variable changes it, without white space and comments. The first is
/// that of Mathlib v4.25.0-rc2 to v4.26.x, the second that of v4.27.0-rc1
/// to v4.31.x.
const AZURE_DEFAULTS: [&str; 2] = [
    "defURL:String:=ifuseFROCachethen\"https://mathlib4.lean-cache.cloud\"\
     else\"https://lakecache.blob.core.windows.net/mathlib4\"",
    "initializeURL:String\u{2190}doleturl?\u{2190}IO.getEnv\"MATHLIB_CACHE_GET_URL\"\
     letdefaultUrl:=ifuseCloudflareCachethen\"https://mathlib4.lean-cache.cloud\"\
     else\"https://lakecache.blob.core.windows.net/mathlib4\"returnurl?.getDdefaultUrl",
];

/// Whether `Cache/Requests.lean` of the Mathlib checkout in `mathlib` reads
/// from [`AZURE_URL`] when no variable changes the server. Mathlib
/// v4.25.0-rc2 to v4.31.x do. zan looks for the code of these versions,
/// not only for the URL, so a fork that names another server, or names
/// Azure only in a comment, does not read Azure. A file that zan cannot
/// read counts as no.
pub fn reads_azure(mathlib: &Path) -> bool {
    let Ok(file) = fs::read(mathlib.join(REQUESTS_FILE)) else {
        return false;
    };
    let code = lean_code(&file);
    AZURE_DEFAULTS
        .iter()
        .any(|text| contains(&code, text.as_bytes()))
}

/// Whether `Cache/Requests.lean` of the Mathlib checkout in `mathlib` has
/// `text`. A file that zan cannot read counts as no.
pub fn requests_has(mathlib: &Path, text: &str) -> bool {
    fs::read(mathlib.join(REQUESTS_FILE)).is_ok_and(|file| contains(&file, text.as_bytes()))
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

/// The Lean source `text` without white space and comments. Strings stay
/// as they are.
fn lean_code(text: &[u8]) -> Vec<u8> {
    let mut code = Vec::with_capacity(text.len());
    let mut i = 0;
    while i < text.len() {
        match text[i] {
            b'"' => {
                let start = i;
                i += 1;
                while i < text.len() && text[i] != b'"' {
                    i += if text[i] == b'\\' { 2 } else { 1 };
                }
                i = (i + 1).min(text.len());
                code.extend_from_slice(&text[start..i]);
            }
            // A character such as '"' or '\"'.
            b'\'' if text.get(i + 2) == Some(&b'\'') && text[i + 1] != b'\\' => {
                code.extend_from_slice(&text[i..i + 3]);
                i += 3;
            }
            b'\'' if text.get(i + 1) == Some(&b'\\') && text.get(i + 3) == Some(&b'\'') => {
                code.extend_from_slice(&text[i..i + 4]);
                i += 4;
            }
            b'-' if text.get(i + 1) == Some(&b'-') => {
                while i < text.len() && text[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if text.get(i + 1) == Some(&b'-') => {
                let mut depth = 0usize;
                while i < text.len() {
                    if text[i..].starts_with(b"/-") {
                        depth += 1;
                        i += 2;
                    } else if text[i..].starts_with(b"-/") {
                        depth -= 1;
                        i += 2;
                        if depth == 0 {
                            break;
                        }
                    } else {
                        i += 1;
                    }
                }
            }
            c if c.is_ascii_whitespace() => i += 1,
            c => {
                code.push(c);
                i += 1;
            }
        }
    }
    code
}

/// Whether `url` is an `http://` URL of another computer.
fn is_remote_http(url: &str) -> bool {
    let url = url.trim();
    url.get(..7)
        .is_some_and(|scheme| scheme.eq_ignore_ascii_case("http://"))
        && !zan_http::is_loopback(url)
}

/// Trim a URL and drop each `/` at its end.
fn normalize_url(url: &str) -> String {
    url.trim().trim_end_matches('/').to_owned()
}

/// A scope is a commit hash: 1 to 64 hex digits.
fn is_valid_scope(scope: &str) -> bool {
    !scope.is_empty() && scope.len() <= 64 && scope.bytes().all(|b| b.is_ascii_hexdigit())
}

/// The `owner/name` of a Git remote URL, as `extractRepoFromUrl` gives it.
///
/// ```
/// use zan_cache_mathlib::location::repo_from_url;
/// assert_eq!(
///     repo_from_url("https://github.com/leanprover-community/mathlib4.git").as_deref(),
///     Some("leanprover-community/mathlib4"),
/// );
/// assert_eq!(repo_from_url("git@github.com:me/mathlib4").as_deref(), Some("me/mathlib4"));
/// ```
pub fn repo_from_url(url: &str) -> Option<String> {
    let url = url.strip_suffix(".git").unwrap_or(url);
    let last = url.rfind('/')?;
    let start = url[..last].rfind(['/', ':'])?;
    Some(url[start + 1..].to_owned())
}

/// The repository of the Mathlib checkout in `dir`, from its Git remote.
///
/// zan uses the remote that the current branch tracks, or `origin`. This is
/// `getRemoteRepo` of Mathlib. The result is `None` if Git fails.
pub fn detect_repo(dir: &Path) -> Option<String> {
    let branch = git(dir, &["rev-parse", "--abbrev-ref", "HEAD"]);
    let remote = branch
        .as_deref()
        .map(|b| b.strip_prefix("heads/").unwrap_or(b))
        .and_then(|b| git(dir, &["config", "--get", &format!("branch.{b}.remote")]))
        .unwrap_or_else(|| "origin".to_owned());
    let is_url = ["https://", "http://", "git@github.com:"]
        .iter()
        .any(|p| remote.starts_with(p));
    let url = if is_url {
        remote
    } else {
        git(dir, &["remote", "get-url", &remote])?
    };
    repo_from_url(&url)
}

/// The commit of the checkout in `dir`.
pub fn head_commit(dir: &Path) -> Option<String> {
    git(dir, &["rev-parse", "HEAD"])
}

/// Run Git in `dir` and give its output without spaces at the ends, or
/// `None` if it fails.
fn git(dir: &Path, args: &[&str]) -> Option<String> {
    let output = Command::new("git")
        .args(args)
        .current_dir(dir)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8(output.stdout).ok()?;
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings(vars: &[(&str, &str)]) -> (Settings, Vec<String>) {
        Settings::from_lookup(|name| {
            vars.iter()
                .find(|(n, _)| *n == name)
                .map(|(_, v)| (*v).to_owned())
        })
        .unwrap()
    }

    #[test]
    fn canonical_repo_reads_master() {
        let (s, _) = settings(&[]);
        let locations = s.locations(CANONICAL_REPO, || panic!("no head needed"));
        assert_eq!(locations.len(), 1);
        assert_eq!(
            locations[0].file_url("00000000000000ab.ltar"),
            "https://cache.mathlib.org/mathlib4-master/f/00000000000000ab.ltar"
        );
    }

    #[test]
    fn forks_read_master_then_their_commit() {
        let (s, _) = settings(&[("MATHLIB_CACHE_BASE_URL", " https://h/ ")]);
        let locations = s.locations("Me/Mathlib4", || Some("abc".into()));
        let urls: Vec<String> = locations.iter().map(|l| l.file_url("x.ltar")).collect();
        assert_eq!(
            urls,
            [
                "https://h/mathlib4-master/f/x.ltar",
                "https://h/mathlib4-forks/f/me/mathlib4/abc/x.ltar"
            ]
        );
    }

    #[test]
    fn get_url_replaces_every_container() {
        let (s, _) = settings(&[
            ("MATHLIB_CACHE_GET_URL", "https://mirror/"),
            ("MATHLIB_CACHE_REPO_SCOPE", "ABC1"),
        ]);
        let urls: Vec<String> = s
            .locations(CANONICAL_REPO, || None)
            .iter()
            .map(|l| l.file_url("x.ltar"))
            .collect();
        assert_eq!(urls, ["https://mirror/f/x.ltar"]);
        let urls: Vec<String> = s
            .locations("me/m", || None)
            .iter()
            .map(|l| l.file_url("x.ltar"))
            .collect();
        assert_eq!(urls, ["https://mirror/f/me/m/ABC1/x.ltar"]);
    }

    #[test]
    fn bad_values() {
        let (s, warnings) = settings(&[
            ("MATHLIB_CACHE_FROM", "master,nope"),
            ("MATHLIB_CACHE_PARALLEL_MAX", "many"),
        ]);
        assert_eq!(s.cache_from, None);
        assert_eq!(s.parallel, DEFAULT_PARALLEL);
        assert_eq!(warnings.len(), 2);
        let error = Settings::from_lookup(|name| {
            (name == "MATHLIB_CACHE_REPO_SCOPE").then(|| "main".to_owned())
        })
        .unwrap_err();
        assert!(matches!(error, Error::Setting { .. }));
        let (s, _) = settings(&[("MATHLIB_CACHE_FROM", "Forks")]);
        assert_eq!(s.cache_from, Some(vec![Container::Forks]));
    }

    #[test]
    fn http_only_for_this_computer() {
        for url in [
            "http://127.0.0.1:8080/",
            "http://localhost",
            "HTTP://[::1]:9000",
        ] {
            let (s, _) = settings(&[("MATHLIB_CACHE_GET_URL", url)]);
            assert_eq!(s.get_url.as_deref(), Some(url.trim_end_matches('/')));
        }
        let (s, _) = settings(&[("MATHLIB_CACHE_BASE_URL", "http://127.0.0.2")]);
        assert_eq!(s.base_url, "http://127.0.0.2");
        for name in ["MATHLIB_CACHE_GET_URL", "MATHLIB_CACHE_BASE_URL"] {
            for (url, shown) in [
                ("http://mirror.example.org/", "http://mirror.example.org/"),
                (" Http://10.0.0.1 ", "http://10.0.0.1/"),
                (
                    "http://user:token@mirror.example.org/c?sig=s",
                    "http://mirror.example.org/c",
                ),
            ] {
                let error =
                    Settings::from_lookup(|n| (n == name).then(|| url.to_owned())).unwrap_err();
                let text = error.to_string();
                assert!(text.contains(name), "{text}");
                assert!(text.contains("https://"), "{text}");
                assert!(text.contains(&format!("`{shown}`")), "{text}");
                assert!(!text.contains("token") && !text.contains("sig="), "{text}");
            }
        }
    }

    /// The code of `Cache/Requests.lean` in Mathlib v4.27.0.
    const REQUESTS_V4_27: &str = "/-- Public URL for mathlib cache -/
initialize URL : String \u{2190} do
  let url? \u{2190} IO.getEnv \"MATHLIB_CACHE_GET_URL\"
  let defaultUrl :=
    if useCloudflareCache then
      \"https://mathlib4.lean-cache.cloud\"
    else
      \"https://lakecache.blob.core.windows.net/mathlib4\"
  return url?.getD defaultUrl
";

    /// The code of `Cache/Requests.lean` in Mathlib v4.25.0-rc2.
    const REQUESTS_V4_25: &str = "def URL : String :=
  if useFROCache then
    \"https://mathlib4.lean-cache.cloud\" -- the new server
  else /- the old server -/
    \"https://lakecache.blob.core.windows.net/mathlib4\"
";

    fn write_requests(dir: &Path, text: &str) {
        fs::create_dir_all(dir.join("Cache")).unwrap();
        fs::write(dir.join(REQUESTS_FILE), text).unwrap();
    }

    #[test]
    fn a_checkout_that_names_azure_reads_it_last() {
        let dir = tempfile::tempdir().unwrap();
        let network = zan_http::Config::default();
        let urls = |s: &Settings, repo: &str, network: &zan_http::Config| -> Vec<String> {
            s.locations_for(repo, dir.path(), network, || Some("abc".into()))
                .iter()
                .map(|l| l.file_url("x.ltar"))
                .collect()
        };
        let (s, _) = settings(&[]);
        assert_eq!(
            urls(&s, CANONICAL_REPO, &network),
            ["https://cache.mathlib.org/mathlib4-master/f/x.ltar"]
        );
        write_requests(dir.path(), REQUESTS_V4_27);
        assert_eq!(
            urls(&s, CANONICAL_REPO, &network),
            [
                "https://cache.mathlib.org/mathlib4-master/f/x.ltar",
                "https://lakecache.blob.core.windows.net/mathlib4/f/x.ltar"
            ]
        );
        assert_eq!(
            urls(&s, "Me/mathlib4", &network),
            [
                "https://cache.mathlib.org/mathlib4-master/f/x.ltar",
                "https://cache.mathlib.org/mathlib4-forks/f/me/mathlib4/abc/x.ltar",
                "https://lakecache.blob.core.windows.net/mathlib4/f/x.ltar",
                "https://lakecache.blob.core.windows.net/mathlib4/f/Me/mathlib4/x.ltar"
            ]
        );
        // A variable that changes the server turns Azure off.
        for vars in [
            &[("MATHLIB_CACHE_GET_URL", "https://mirror")][..],
            &[("MATHLIB_CACHE_BASE_URL", "https://other.example")],
            &[("MATHLIB_CACHE_FROM", "master")],
            &[("MATHLIB_CACHE_USE_CLOUDFLARE", "1")],
            &[("USE_FRO_CACHE", "true")],
        ] {
            let (s, _) = settings(vars);
            let urls = urls(&s, CANONICAL_REPO, &network);
            assert!(
                urls.iter().all(|u| !u.starts_with(AZURE_URL)),
                "{vars:?}: {urls:?}"
            );
        }
        // Offline, zan asks no server that the user did not name.
        let offline = zan_http::Config {
            offline: true,
            ..zan_http::Config::default()
        };
        assert_eq!(urls(&s, CANONICAL_REPO, &offline).len(), 1);
    }

    #[test]
    fn with_mirrors_azure_needs_its_own_mirror() {
        let dir = tempfile::tempdir().unwrap();
        write_requests(dir.path(), REQUESTS_V4_25);
        let (s, _) = settings(&[]);
        let mut network = zan_http::Config::default();
        network
            .mirrors
            .add(DEFAULT_BASE_URL, "https://mirror.example/mathlib-org")
            .unwrap();
        assert!(!may_ask_azure(&network));
        assert_eq!(
            s.locations_for(CANONICAL_REPO, dir.path(), &network, || None)
                .len(),
            1
        );
        network
            .mirrors
            .add(AZURE_URL, "https://mirror.example/azure")
            .unwrap();
        assert!(may_ask_azure(&network));
        let roots: Vec<_> = s
            .locations_for(CANONICAL_REPO, dir.path(), &network, || None)
            .iter()
            .map(|l| l.root().to_owned())
            .collect();
        assert_eq!(
            roots,
            [
                DEFAULT_BASE_URL.to_owned() + "/mathlib4-master",
                AZURE_URL.to_owned()
            ]
        );
    }

    #[test]
    fn only_the_code_of_mathlib_reads_azure() {
        let dir = tempfile::tempdir().unwrap();
        let reads = |text: &str| {
            write_requests(dir.path(), text);
            reads_azure(dir.path())
        };
        assert!(reads(REQUESTS_V4_25));
        assert!(reads(REQUESTS_V4_27));
        assert!(reads(&format!("def c := '\"'\n{REQUESTS_V4_27}")));
        // A fork that names another server.
        assert!(!reads(&REQUESTS_V4_27.replace(
            "https://lakecache.blob.core.windows.net/mathlib4",
            "https://cache.example.org/mathlib4"
        )));
        assert!(!reads(
            &REQUESTS_V4_27.replace("url?.getD defaultUrl", "url?.getD \"https://other\"")
        ));
        // Azure only in a comment or in a string.
        assert!(!reads(&format!("/- {REQUESTS_V4_25} -/")));
        assert!(!reads(
            "-- else \"https://lakecache.blob.core.windows.net/mathlib4\"\n"
        ));
        assert!(!reads(&format!(
            "def s := \"{}\"",
            REQUESTS_V4_25.replace('"', "\\\"")
        )));
        // Mathlib v4.32.0 has no Azure.
        assert!(!reads(
            "def URL : String := \"https://mathlib4.lean-cache.cloud\"\n"
        ));
    }

    #[test]
    fn repos_from_urls() {
        assert_eq!(
            repo_from_url("https://github.com/a/b").as_deref(),
            Some("a/b")
        );
        assert_eq!(repo_from_url("b"), None);
    }
}
