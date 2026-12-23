//! Remote URLs: parse a URL, check its protocol, normalize it and name the
//! store repository for it.

use std::fmt;

use crate::error::Error;

/// The transport protocol of a remote, with git's name for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Scheme {
    /// `https://`.
    Https,
    /// `ssh://`, `git+ssh://`, `ssh+git://`, or the short form
    /// `git@github.com:owner/repo`.
    Ssh,
    /// `http://`, with no encryption.
    Http,
    /// `git://`, with no encryption and no authentication.
    Git,
    /// `file://` or a local path.
    File,
}

impl Scheme {
    /// The name of the protocol in git's `protocol.<name>.allow` setting.
    pub const fn as_str(self) -> &'static str {
        match self {
            Scheme::Https => "https",
            Scheme::Ssh => "ssh",
            Scheme::Http => "http",
            Scheme::Git => "git",
            Scheme::File => "file",
        }
    }

    /// All protocols that zan knows, in the order of [`Scheme::as_str`].
    pub const ALL: [Scheme; 5] = [
        Scheme::Https,
        Scheme::Ssh,
        Scheme::Http,
        Scheme::Git,
        Scheme::File,
    ];
}

impl fmt::Display for Scheme {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Where a URL comes from. The origin decides which protocols zan allows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Origin {
    /// The user wrote the URL: the lakefile or the manifest of the root
    /// package, or a command line argument.
    User,
    /// The URL comes from a dependency, for example from the lakefile of a
    /// package that the root package requires, or from Reservoir.
    Dependency,
}

/// A remote URL that passed the checks of [`RemoteUrl::parse`].
///
/// The text stays exactly as given, because git needs it to fetch. It can
/// hold a user name and a password. Use [`RemoteUrl::redacted`] in
/// messages and [`RemoteUrl::normalized`] for the identity of the remote.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct RemoteUrl {
    text: String,
    scheme: Scheme,
    normalized: String,
}

impl fmt::Debug for RemoteUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RemoteUrl")
            .field("url", &self.redacted())
            .field("scheme", &self.scheme)
            .field("normalized", &self.normalized)
            .finish_non_exhaustive()
    }
}

impl RemoteUrl {
    /// Parses and checks a URL.
    ///
    /// - `https` and `ssh` are always allowed.
    /// - `http` and `git://` are allowed only from the user, and
    ///   [`RemoteUrl::warning`] then has a warning.
    /// - A local path or `file://` is allowed only from the user.
    /// - Other forms are errors, for example `ext::` and `fd::`.
    ///
    /// ```
    /// use zan_git::{Origin, RemoteUrl, Scheme};
    ///
    /// let url = RemoteUrl::parse("git@github.com:leanprover/Lean4.git", Origin::Dependency)?;
    /// assert_eq!(url.scheme(), Scheme::Ssh);
    /// assert_eq!(url.normalized(), "ssh://github.com/leanprover/Lean4");
    /// assert!(RemoteUrl::parse("http://example.com/a", Origin::Dependency).is_err());
    /// # Ok::<(), zan_git::Error>(())
    /// ```
    pub fn parse(url: &str, origin: Origin) -> Result<Self, Error> {
        let bad = |reason: &str| Error::BadUrl {
            url: redact(url),
            reason: reason.to_owned(),
        };
        if url.is_empty() {
            return Err(bad("the URL is empty"));
        }
        if url.starts_with('-') {
            return Err(bad("a URL cannot start with `-`"));
        }
        if url.chars().any(char::is_control) {
            return Err(bad("the URL has a control character"));
        }
        let (scheme, normalized) = match url.find("://") {
            Some(at) => full_url(&url[..at], &url[at + 3..]).map_err(bad)?,
            None if url.contains("::") => {
                return Err(bad(
                    "zan does not run git remote helpers (`<transport>::<address>`)",
                ));
            }
            None => match scp_like(url) {
                Some((host, path)) => {
                    check_host(host).map_err(bad)?;
                    (Scheme::Ssh, normalize("ssh", host, path))
                }
                None => (Scheme::File, format!("file://{}", trim_path(url))),
            },
        };
        let allowed = match scheme {
            Scheme::Https | Scheme::Ssh => true,
            Scheme::Http | Scheme::Git | Scheme::File => origin == Origin::User,
        };
        if !allowed {
            return Err(Error::ProtocolRefused {
                url: redact(url),
                scheme,
            });
        }
        Ok(Self {
            text: url.to_owned(),
            scheme,
            normalized,
        })
    }

    /// The URL exactly as given. It can hold a password, so do not print it.
    pub fn as_str(&self) -> &str {
        &self.text
    }

    /// The protocol of the URL.
    pub fn scheme(&self) -> Scheme {
        self.scheme
    }

    /// The identity of the remote:
    /// - the scheme and the host in lower case;
    /// - no user name and no password;
    /// - no trailing `/` and `.git`;
    /// - `git@host:owner/repo` as `ssh://host/owner/repo`.
    ///
    /// Two URLs with the same normalized form share one store repository.
    pub fn normalized(&self) -> &str {
        &self.normalized
    }

    /// The name of the store repository: the first 16 hex digits of the
    /// BLAKE3 hash of [`RemoteUrl::normalized`].
    pub fn id(&self) -> RepoId {
        RepoId::of(&self.normalized)
    }

    /// The URL without a user name and a password, for messages.
    pub fn redacted(&self) -> String {
        redact(&self.text)
    }

    /// The user name of the URL, with no password.
    pub(crate) fn user(&self) -> Option<&str> {
        let authority = match self.text.find("://") {
            Some(at) => self.text[at + 3..].split('/').next()?,
            None => self.text.split(':').next()?,
        };
        let (user, _) = authority.rsplit_once('@')?;
        Some(user.split_once(':').map_or(user, |(name, _)| name))
    }

    /// The URL with the path as given, the host in lower case, `ssh://`
    /// for the short ssh form, no user name and no password. `None` for a
    /// path on the disk.
    pub(crate) fn address(&self) -> Option<String> {
        let (host, path) = match self.text.find("://") {
            Some(at) => {
                let rest = &self.text[at + 3..];
                rest.split_at(rest.find('/').unwrap_or(rest.len()))
            }
            None => scp_like(&self.text)?,
        };
        if self.scheme == Scheme::File {
            return None;
        }
        let host = host.rfind('@').map_or(host, |at| &host[at + 1..]);
        let slash = if path.is_empty() || path.starts_with('/') {
            ""
        } else {
            "/"
        };
        let host = host.to_ascii_lowercase();
        Some(format!("{}://{host}{slash}{path}", self.scheme))
    }

    /// The URL of a mirror, which the user wrote. A URL that zan cannot
    /// read stays as it is, so that git fails and does not ask the
    /// upstream remote.
    pub(crate) fn of_mirror(url: String) -> Self {
        Self::parse(&url, Origin::User).unwrap_or_else(|_| Self {
            scheme: Scheme::Https,
            normalized: redact(&url),
            text: url,
        })
    }

    /// A warning for a protocol with no encryption, or `None`.
    pub fn warning(&self) -> Option<String> {
        match self.scheme {
            Scheme::Http | Scheme::Git => Some(format!(
                "{} uses {}://, which has no encryption. Anyone on the network can change the code that zan gets. Use https:// if the server has it.",
                self.redacted(),
                self.scheme
            )),
            _ => None,
        }
    }
}

impl fmt::Display for RemoteUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.redacted())
    }
}

/// The name of a store repository: 16 lowercase hex digits.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct RepoId(String);

impl RepoId {
    /// The id for a normalized URL.
    pub fn of(normalized: &str) -> Self {
        let hash = blake3::hash(normalized.as_bytes());
        Self(hash.to_hex()[..16].to_owned())
    }

    /// The id as text.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for RepoId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Removes a user name and a password from a URL, for messages. A text
/// that is not a URL comes back unchanged.
///
/// ```
/// assert_eq!(
///     zan_git::redact("https://user:secret@github.com/a/b"),
///     "https://github.com/a/b"
/// );
/// assert_eq!(zan_git::redact("git@github.com:a/b"), "github.com:a/b");
/// ```
pub fn redact(url: &str) -> String {
    if let Some(at) = url.find("://") {
        let rest = &url[at + 3..];
        let end = rest.find('/').unwrap_or(rest.len());
        if let Some(user) = rest[..end].rfind('@') {
            return format!("{}{}", &url[..at + 3], &rest[user + 1..]);
        }
        return url.to_owned();
    }
    match scp_like(url) {
        Some((host, path)) if url.contains('@') => format!("{host}:{path}"),
        _ => url.to_owned(),
    }
}

/// Parses `scheme://authority/path`. Gives the scheme and the normalized
/// URL.
fn full_url(scheme: &str, rest: &str) -> Result<(Scheme, String), &'static str> {
    let scheme = match scheme.to_ascii_lowercase().as_str() {
        "https" => Scheme::Https,
        "ssh" | "git+ssh" | "ssh+git" => Scheme::Ssh,
        "http" => Scheme::Http,
        "git" => Scheme::Git,
        "file" => Scheme::File,
        _ => return Err("zan knows only https, ssh, http, git and file URLs"),
    };
    let end = rest.find('/').unwrap_or(rest.len());
    let (authority, path) = rest.split_at(end);
    let host = authority
        .rfind('@')
        .map_or(authority, |at| &authority[at + 1..]);
    if scheme == Scheme::File {
        return Ok((scheme, format!("file://{host}{}", trim_path(path))));
    }
    check_host(host)?;
    Ok((scheme, normalize(scheme.as_str(), host, path)))
}

/// Splits the short ssh form `[user@]host:path`. A colon after a slash,
/// and a one letter host such as `C:`, mean a local path.
fn scp_like(url: &str) -> Option<(&str, &str)> {
    let colon = url.find(':')?;
    if url[..colon].contains('/') || url[..colon].contains('\\') {
        return None;
    }
    let host = &url[..colon];
    let host = host.rfind('@').map_or(host, |at| &host[at + 1..]);
    if host.len() <= 1 {
        return None;
    }
    Some((host, &url[colon + 1..]))
}

fn check_host(host: &str) -> Result<(), &'static str> {
    if host.is_empty() {
        return Err("the URL has no host");
    }
    if host.starts_with('-') {
        return Err("a host cannot start with `-`");
    }
    Ok(())
}

fn normalize(scheme: &str, host: &str, path: &str) -> String {
    let path = trim_path(path);
    let slash = if path.is_empty() || path.starts_with('/') {
        ""
    } else {
        "/"
    };
    format!("{scheme}://{}{slash}{path}", host.to_ascii_lowercase())
}

/// Removes trailing slashes, then one `.git`, then trailing slashes.
fn trim_path(path: &str) -> &str {
    let path = path.trim_end_matches('/');
    path.strip_suffix(".git")
        .unwrap_or(path)
        .trim_end_matches('/')
}

#[cfg(test)]
mod tests {
    use super::*;

    fn norm(url: &str) -> String {
        RemoteUrl::parse(url, Origin::User)
            .unwrap()
            .normalized()
            .to_owned()
    }

    #[test]
    fn normalizes_as_the_spec_says() {
        let same = [
            "https://github.com/leanprover-community/mathlib4",
            "https://github.com/leanprover-community/mathlib4.git",
            "https://github.com/leanprover-community/mathlib4/",
            "https://github.com/leanprover-community/mathlib4.git/",
            "HTTPS://GitHub.com/leanprover-community/mathlib4",
            "https://user:token@github.com/leanprover-community/mathlib4",
        ];
        for url in same {
            assert_eq!(
                norm(url),
                "https://github.com/leanprover-community/mathlib4",
                "{url}"
            );
        }
        // The path keeps its case.
        assert_eq!(norm("https://github.com/A/B"), "https://github.com/A/B");
        assert_eq!(norm("git@GitHub.com:a/b.git"), "ssh://github.com/a/b");
        assert_eq!(norm("ssh://git@github.com/a/b"), "ssh://github.com/a/b");
        assert_eq!(norm("git+ssh://github.com/a/b"), "ssh://github.com/a/b");
        assert_eq!(
            norm("http://example.com:8080/a/"),
            "http://example.com:8080/a"
        );
        assert_eq!(norm("git://example.com/a"), "git://example.com/a");
        assert_eq!(norm("/srv/git/a.git"), "file:///srv/git/a");
        assert_eq!(norm("file:///srv/git/a"), "file:///srv/git/a");
        assert_eq!(norm("../a"), "file://../a");
        assert_eq!(norm(r"C:\src\a"), r"file://C:\src\a");
    }

    #[test]
    fn the_id_is_16_hex_digits_of_the_normalized_url() {
        let a = RemoteUrl::parse("https://github.com/a/b.git", Origin::User).unwrap();
        let b = RemoteUrl::parse("https://x:y@GITHUB.com/a/b/", Origin::User).unwrap();
        assert_eq!(a.id(), b.id());
        assert_eq!(a.id().as_str().len(), 16);
        assert!(a.id().as_str().bytes().all(|c| c.is_ascii_hexdigit()));
        assert_eq!(
            a.id().as_str(),
            &blake3::hash(b"https://github.com/a/b").to_hex()[..16]
        );
        let c = RemoteUrl::parse("https://github.com/a/c", Origin::User).unwrap();
        assert_ne!(a.id(), c.id());
    }

    #[test]
    fn https_and_ssh_are_allowed_from_anywhere() {
        for url in ["https://h/a", "ssh://h/a", "git@gh:a", "git+ssh://h/a"] {
            RemoteUrl::parse(url, Origin::Dependency).unwrap();
        }
    }

    #[test]
    fn http_git_and_file_need_the_user() {
        for (url, scheme) in [
            ("http://h/a", Scheme::Http),
            ("git://h/a", Scheme::Git),
            ("file:///a", Scheme::File),
            ("/a/b", Scheme::File),
            ("a/b", Scheme::File),
        ] {
            let err = RemoteUrl::parse(url, Origin::Dependency).unwrap_err();
            assert!(
                matches!(err, Error::ProtocolRefused { scheme: s, .. } if s == scheme),
                "{url}: {err}"
            );
            let ok = RemoteUrl::parse(url, Origin::User).unwrap();
            assert_eq!(ok.scheme(), scheme);
            assert_eq!(
                ok.warning().is_some(),
                matches!(scheme, Scheme::Http | Scheme::Git),
                "{url}"
            );
        }
    }

    #[test]
    fn bad_urls_are_errors() {
        for url in [
            "",
            "-uhttps://h/a",
            "ext::sh -c touch% /tmp/x",
            "fd::3",
            "https://h/a\nb",
            "ftp://h/a",
            "https:///a",
            "https://-oProxyCommand=x/a",
            "ssh://-oProxyCommand=x/a",
            "-oProxyCommand=x:a",
        ] {
            let err = RemoteUrl::parse(url, Origin::User).unwrap_err();
            assert!(matches!(err, Error::BadUrl { .. }), "{url}: {err}");
        }
    }

    #[test]
    fn messages_do_not_show_passwords() {
        let url = RemoteUrl::parse("https://me:secret@github.com/a/b", Origin::User).unwrap();
        assert_eq!(url.redacted(), "https://github.com/a/b");
        assert_eq!(url.to_string(), "https://github.com/a/b");
        assert!(!format!("{url:?}").contains("secret"));
        let err = RemoteUrl::parse("ftp://me:secret@h/a", Origin::User).unwrap_err();
        assert!(!err.to_string().contains("secret"), "{err}");
        assert_eq!(redact("https://h/a@b"), "https://h/a@b");
        assert_eq!(redact("/srv/a"), "/srv/a");
    }
}
