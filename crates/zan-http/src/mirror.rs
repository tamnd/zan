//! Mirrors: other servers that zan asks in place of the upstream servers.

use std::fmt;

use reqwest::Url;

use crate::error::{Error, ErrorKind, redact, redact_url};
use crate::url_is_loopback;

/// The name of the setting in errors.
const SETTING: &str = "--mirror";

/// Query parameters that give access to a file on the upstream server, in
/// lower case. zan does not send them to a mirror.
const SECRET_PARAMETERS: [&str; 6] = [
    "signature",
    "sig",
    "token",
    "access_token",
    "awsaccesskeyid",
    "googleaccessid",
];

/// The start of more names of such parameters.
const SECRET_PREFIXES: [&str; 2] = ["x-amz-", "x-goog-"];

/// The mirrors of a [`Client`](crate::Client).
///
/// Each mirror is a pair of an upstream URL prefix and the URL that stands
/// in for it. A prefix ends at a `/`, so `https://h/a` does not cover
/// `https://h/ab`. If two prefixes cover a URL, the longer one wins.
///
/// zan asks the mirror only. It never falls back to the upstream server.
/// It sends no user name, password or signature of the upstream URL to the
/// mirror.
///
/// ```
/// use zan_http::Mirrors;
///
/// let mut mirrors = Mirrors::default();
/// mirrors.add("https://cache.mathlib.org", "https://mirror.example/mathlib/")?;
/// let found = mirrors.find("https://user:secret@cache.mathlib.org/f/a.ltar").unwrap();
/// assert_eq!(found.url, "https://mirror.example/mathlib/f/a.ltar");
/// assert_eq!(found.upstream, "https://cache.mathlib.org");
/// assert!(mirrors.find("https://cache.mathlib.org.example/f").is_none());
/// # Ok::<(), zan_http::Error>(())
/// ```
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Mirrors {
    rules: Vec<Rule>,
}

#[derive(Clone, PartialEq, Eq)]
struct Rule {
    /// The upstream prefix, with no `/` at the end and no user name.
    upstream: String,
    /// The mirror, with no `/` at the end. It can hold a password.
    url: String,
    /// The mirror without its user name and password.
    plain: String,
}

/// The URL on a mirror, from [`Mirrors::find`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mirrored {
    /// The URL to ask. It can hold the user name and the password of the
    /// mirror.
    pub url: String,
    /// The upstream prefix that the mirror stands in for.
    pub upstream: String,
}

/// The redirect policy refused a redirect that leaves the mirrors.
#[derive(Debug)]
pub(crate) struct RefusedRedirect {
    /// The URL of the redirect, without credentials and without the query.
    pub(crate) to: String,
    /// The upstream prefix that covers it.
    pub(crate) upstream: String,
}

impl fmt::Display for RefusedRedirect {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "a redirect to {}, but {} has a mirror",
            self.to, self.upstream
        )
    }
}

impl std::error::Error for RefusedRedirect {}

impl fmt::Debug for Mirrors {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_map()
            .entries(self.rules.iter().map(|r| (&r.upstream, &r.plain)))
            .finish()
    }
}

impl Mirrors {
    /// Ask `url` in place of `upstream`.
    ///
    /// # Errors
    ///
    /// - `upstream` is not an `https`, `http`, `ssh` or `git` URL, or it has
    ///   a user name.
    /// - `url` is not an `https`, `ssh` or `file` URL. It can be an `http`
    ///   URL of this computer.
    /// - One of them has a query or a fragment.
    /// - `upstream` has a mirror with another URL.
    pub fn add(&mut self, upstream: &str, url: &str) -> Result<(), Error> {
        let bad = |want: &'static str| {
            let value = format!("{}={}", redact_url(upstream), redact_url(url));
            Error::new(
                ErrorKind::Setting {
                    name: SETTING,
                    value,
                    want,
                },
                String::new(),
            )
        };
        let from = Url::parse(upstream)
            .ok()
            .filter(|u| matches!(u.scheme(), "https" | "http" | "ssh" | "git"))
            .filter(|u| u.host_str().is_some_and(|h| !h.is_empty()))
            .ok_or_else(|| {
                bad("a known name or an upstream URL before the `=`, for example https://github.com")
            })?;
        if !from.username().is_empty() || from.password().is_some() {
            return Err(bad("an upstream URL with no user name and no password"));
        }
        let to = Url::parse(url)
            .ok()
            .filter(|u| match u.scheme() {
                "https" | "ssh" => u.host_str().is_some_and(|h| !h.is_empty()),
                "file" => u.path().len() > 1,
                "http" => url_is_loopback(u),
                _ => false,
            })
            .ok_or_else(|| {
                bad("an https:// URL after the `=`; zan takes http:// only for this computer")
            })?;
        if [&from, &to]
            .iter()
            .any(|u| u.query().is_some() || u.fragment().is_some())
        {
            return Err(bad("URLs with no `?` and no `#`"));
        }
        let rule = Rule {
            upstream: trimmed(address(&from)),
            url: trimmed(to.to_string()),
            plain: trimmed(address(&to)),
        };
        if let Some(other) = self.rules.iter().find(|r| r.upstream == rule.upstream) {
            if other.url == rule.url {
                return Ok(());
            }
            return Err(bad("one mirror for each upstream URL"));
        }
        self.rules.push(rule);
        Ok(())
    }

    /// Whether there are no mirrors.
    pub fn is_empty(&self) -> bool {
        self.rules.is_empty()
    }

    /// Each upstream prefix and the mirror for it. The mirror has no user
    /// name and no password.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &str)> {
        self.rules
            .iter()
            .map(|r| (r.upstream.as_str(), r.plain.as_str()))
    }

    /// The URL to ask in place of `url`. `None` if no mirror covers `url`,
    /// or if `url` is not a valid URL.
    ///
    /// Another program can accept a URL that is not valid here. Use
    /// [`Mirrors::try_find`] before such a program asks `url` itself.
    pub fn find(&self, url: &str) -> Option<Mirrored> {
        self.try_find(url).ok().flatten()
    }

    /// Like [`Mirrors::find`], but a URL that zan cannot read is an error
    /// when there are mirrors, because one of them can be for that server.
    ///
    /// # Errors
    ///
    /// `url` is not a valid URL ([`ErrorKind::BadUrl`]), and there are
    /// mirrors.
    pub fn try_find(&self, url: &str) -> Result<Option<Mirrored>, Error> {
        if self.is_empty() {
            return Ok(None);
        }
        let url = parse(url)?;
        Ok(self.mirrored(&url))
    }

    fn mirrored(&self, url: &Url) -> Option<Mirrored> {
        let address = address(url);
        let (rule, rest) = self.rule(&address)?;
        let mut text = format!("{}{rest}", rule.url);
        if let Some(query) = url.query() {
            let kept: Vec<&str> = query.split('&').filter(|p| !is_secret(p)).collect();
            if !kept.is_empty() {
                text.push('?');
                text.push_str(&kept.join("&"));
            }
        }
        Some(Mirrored {
            url: text,
            upstream: rule.upstream.clone(),
        })
    }

    /// The error for a redirect to `url` that leaves the mirrors: a mirror
    /// stands in for `url`, and `url` is not on a mirror.
    pub(crate) fn refuse_redirect(&self, url: &Url) -> Option<RefusedRedirect> {
        if self.is_empty() {
            return None;
        }
        let address = address(url);
        let (rule, _) = self.rule(&address)?;
        let on_a_mirror = self
            .rules
            .iter()
            .any(|r| rest_after(&address, &r.plain).is_some());
        (!on_a_mirror).then(|| RefusedRedirect {
            to: redact(url),
            upstream: rule.upstream.clone(),
        })
    }

    /// The rule with the longest prefix of `address`, and the rest of
    /// `address`.
    fn rule<'a>(&self, address: &'a str) -> Option<(&Rule, &'a str)> {
        self.rules
            .iter()
            .filter_map(|rule| Some((rule, rest_after(address, &rule.upstream)?)))
            .max_by_key(|(rule, _)| rule.upstream.len())
    }
}

/// The text of `address` after `prefix`, if the prefix ends at a `/` or at
/// the end of `address`.
fn rest_after<'a>(address: &'a str, prefix: &str) -> Option<&'a str> {
    address
        .strip_prefix(prefix)
        .filter(|rest| rest.is_empty() || rest.starts_with('/'))
}

/// `scheme://host[:port]/path`, with the host in lower case. It has no
/// port if this is the default port of the scheme.
fn address(url: &Url) -> String {
    let host = url.host_str().unwrap_or_default().to_ascii_lowercase();
    // `Url` knows the default ports of http and https only.
    let port = url
        .port()
        .filter(|port| !matches!((url.scheme(), port), ("ssh", 22) | ("git", 9418)))
        .map_or_default(|port| format!(":{port}"));
    format!("{}://{host}{port}{}", url.scheme(), url.path())
}

fn trimmed(mut url: String) -> String {
    url.truncate(url.trim_end_matches('/').len());
    url
}

/// Whether `parameter`, for example `sig=abc`, gives access to a file.
fn is_secret(parameter: &str) -> bool {
    let name = parameter
        .split('=')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    SECRET_PARAMETERS.contains(&name.as_str())
        || SECRET_PREFIXES.iter().any(|p| name.starts_with(p))
}

/// The URL to ask for `url`, parsed, and the upstream prefix if it is on a
/// mirror.
pub(crate) fn resolve(mirrors: &Mirrors, url: &str) -> Result<(Url, Option<String>), Error> {
    let (text, upstream) = match mirrors.find(url) {
        Some(found) => (found.url, Some(found.upstream)),
        None => (url.to_owned(), None),
    };
    Ok((parse(&text)?, upstream))
}

fn parse(url: &str) -> Result<Url, Error> {
    Url::parse(url).map_err(|e| Error::new(ErrorKind::BadUrl, redact_url(url)).with_source(e))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mirrors(pairs: &[(&str, &str)]) -> Mirrors {
        let mut mirrors = Mirrors::default();
        for (upstream, url) in pairs {
            mirrors.add(upstream, url).unwrap();
        }
        mirrors
    }

    fn url_of(mirrors: &Mirrors, url: &str) -> Option<String> {
        mirrors.find(url).map(|found| found.url)
    }

    #[test]
    fn a_prefix_ends_at_a_slash() {
        let m = mirrors(&[
            ("https://h.example/a/", "https://m.example/x/"),
            ("https://H2.example", "http://127.0.0.1:80/y"),
        ]);
        for (url, mirror) in [
            ("https://h.example/a", Some("https://m.example/x")),
            ("https://h.example/a/b", Some("https://m.example/x/b")),
            ("https://h.example/a?q=1", Some("https://m.example/x?q=1")),
            ("https://H.example:443/a/b#f", Some("https://m.example/x/b")),
            ("https://u:p@h.example/a/b", Some("https://m.example/x/b")),
            ("https://h.example/ab", None),
            ("https://h.example/a/../b", None),
            ("https://h.example/A/b", None),
            ("https://h.example:8443/a/b", None),
            ("http://h.example/a/b", None),
            ("https://h2.example/b", Some("http://127.0.0.1/y/b")),
            ("https://h2.example.org/b", None),
            ("not a url", None),
        ] {
            assert_eq!(url_of(&m, url).as_deref(), mirror, "{url}");
        }
    }

    #[test]
    fn the_longest_prefix_wins() {
        let all = ("https://h.example", "https://all.example");
        let one = ("https://h.example/a", "https://one.example");
        for m in [mirrors(&[all, one]), mirrors(&[one, all])] {
            assert_eq!(
                url_of(&m, "https://h.example/a/f").unwrap(),
                "https://one.example/f"
            );
            assert_eq!(
                url_of(&m, "https://h.example/b").unwrap(),
                "https://all.example/b"
            );
        }
    }

    #[test]
    fn ssh_and_file_urls_for_git() {
        let m = mirrors(&[
            ("ssh://GitHub.com", "ssh://git@git.example:2222/gh"),
            ("https://github.com", "file:///srv/git"),
        ]);
        assert_eq!(
            url_of(&m, "ssh://git@github.com/a/b.git").unwrap(),
            "ssh://git@git.example:2222/gh/a/b.git"
        );
        // 22 is the default port of ssh.
        assert_eq!(
            url_of(&m, "ssh://git@github.com:22/a/b").unwrap(),
            "ssh://git@git.example:2222/gh/a/b"
        );
        assert_eq!(url_of(&m, "ssh://git@github.com:443/a/b"), None);
        assert_eq!(
            url_of(&m, "https://github.com/a/b").unwrap(),
            "file:///srv/git/a/b"
        );
    }

    #[test]
    fn a_url_that_zan_cannot_read_is_an_error_if_there_are_mirrors() {
        let m = mirrors(&[("https://h.example", "https://m.example")]);
        for url in [
            "https://h.example:99999/a",
            "ssh://h example/a",
            "ssh://[/a",
        ] {
            let e = m.try_find(url).unwrap_err();
            assert_eq!(e.kind(), &ErrorKind::BadUrl, "{url}");
            assert_eq!(Mirrors::default().try_find(url).unwrap(), None);
            assert_eq!(m.find(url), None);
        }
        assert_eq!(m.try_find("https://other.example/a").unwrap(), None);
        assert!(m.try_find("https://h.example/a").unwrap().is_some());
    }

    #[test]
    fn a_mirror_gets_no_secrets_of_the_upstream_url() {
        let m = mirrors(&[("https://h.example", "https://me:pw@m.example")]);
        assert_eq!(
            url_of(
                &m,
                "https://u:p@h.example/f?X-Amz-Signature=s&rev=1&X-Amz-Date=d&sig=x&b"
            )
            .unwrap(),
            "https://me:pw@m.example/f?rev=1&b"
        );
        assert_eq!(
            url_of(&m, "https://h.example/f?Signature=s").unwrap(),
            "https://me:pw@m.example/f"
        );
        // The password of the mirror is not in debug text.
        let text = format!("{m:?}");
        assert!(text.contains("https://m.example"), "{text}");
        assert!(!text.contains("pw"), "{text}");
        assert_eq!(
            m.iter().collect::<Vec<_>>(),
            [("https://h.example", "https://m.example")]
        );
    }

    #[test]
    fn redirects_that_leave_the_mirrors() {
        let m = mirrors(&[
            ("https://h.example", "https://h.example/mirror"),
            ("https://up.example", "https://m.example"),
        ]);
        let refused = |url: &str| {
            let refused = m.refuse_redirect(&Url::parse(url).unwrap())?;
            assert_eq!(refused.to, "https://up.example/f");
            Some(refused.upstream)
        };
        assert_eq!(
            refused("https://u:p@up.example/f?sig=s").as_deref(),
            Some("https://up.example")
        );
        assert_eq!(refused("https://m.example/f"), None);
        assert_eq!(refused("https://storage.example/f"), None);
        // This mirror is on the upstream server.
        assert_eq!(refused("https://h.example/mirror/f"), None);
        let url = Url::parse("https://h.example/f").unwrap();
        assert!(m.refuse_redirect(&url).is_some());
        assert!(Mirrors::default().refuse_redirect(&url).is_none());
    }

    #[test]
    fn bad_mirrors() {
        for (upstream, url) in [
            ("nonsense", "https://m.example"),
            ("file:///a", "https://m.example"),
            ("https://u@h.example", "https://m.example"),
            ("https://h.example/?a", "https://m.example"),
            ("https://h.example", "http://m.example"),
            ("https://h.example", "m.example"),
            ("https://h.example", "ftp://m.example"),
            ("https://h.example", "file:///"),
            ("https://h.example", "https://m.example/#f"),
        ] {
            let e = Mirrors::default().add(upstream, url).unwrap_err();
            assert_eq!(e.code(), zan_errors::Code::SettingInvalid);
            assert!(e.to_string().contains("--mirror"), "{e}");
        }
        let mut m = mirrors(&[("https://h.example", "https://a.example")]);
        m.add("https://h.example/", "https://a.example/").unwrap();
        let e = m
            .add("https://h.example", "https://u:secret@b.example")
            .unwrap_err()
            .to_string();
        assert!(e.contains("one mirror for each upstream URL"), "{e}");
        assert!(!e.contains("secret"), "{e}");
    }
}
