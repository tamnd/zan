//! `zan doctor --report`: a Markdown block for a bug report, with no
//! private data.
//!
//! The home directory becomes `~`, the user and host names become `<user>`
//! and `<host>`, URLs lose their credentials and query strings, and tokens
//! are removed. zan never sends the report; the user pastes it.

use std::fmt::Write as _;
use std::process::Command;

use super::{Doctor, env};

/// The prefixes of GitHub tokens.
const GITHUB_TOKENS: [&str; 6] = ["ghp_", "gho_", "ghu_", "ghs_", "ghr_", "github_pat_"];

/// The prefixes of AWS access key IDs.
const AWS_KEYS: [&str; 2] = ["AKIA", "ASIA"];

/// The report: the versions, the settings and the checks.
pub(super) fn markdown(d: &Doctor<'_>, utf8: bool) -> String {
    let mut text = String::from("### zan doctor report\n\n");
    let target = zan_self::TARGET.unwrap_or("an unknown target");
    let _ = writeln!(text, "- zan {} for {target}", crate::VERSION);
    let _ = writeln!(
        text,
        "- {} {}, {}",
        std::env::consts::OS,
        std::env::consts::ARCH,
        kernel().unwrap_or_else(|| "unknown kernel".to_owned())
    );
    if let Some(cx) = &d.cx {
        let _ = writeln!(text, "- store: {}", d.show(&cx.dirs.cache));
    }
    if let Some(settings) = &d.settings
        && let Some((name, owner)) = settings.default_toolchain()
    {
        let owner = match owner {
            zan_toolchain::Owner::Zan => "zan",
            zan_toolchain::Owner::Elan => "elan",
        };
        let _ = writeln!(text, "- default toolchain: {name} (from {owner})");
    }
    let vars = settings_vars();
    if !vars.is_empty() {
        let _ = writeln!(text, "- environment: {}", vars.join(", "));
    }
    let _ = write!(
        text,
        "\n```text\n{}\n{}{}\n```\n",
        d.header(),
        d.lines(utf8),
        d.footer()
    );
    Redactor::from_env(d).redact(&text)
}

/// The variables that change what zan, elan and Lake do, as `NAME=value`.
fn settings_vars() -> Vec<String> {
    let mut vars: Vec<String> = std::env::vars_os()
        .filter_map(|(name, value)| {
            let name = name.into_string().ok()?;
            let ours = ["ZAN_", "ELAN_", "LAKE_"]
                .iter()
                .any(|p| name.starts_with(p));
            if !ours {
                return None;
            }
            if is_secret_name(&name) {
                return Some(format!("{name}=<hidden>"));
            }
            Some(format!("{name}={}", value.to_string_lossy()))
        })
        .collect();
    vars.sort();
    vars
}

/// Tell if a variable holds a password, a token or a key.
fn is_secret_name(name: &str) -> bool {
    let name = name.to_ascii_uppercase();
    ["TOKEN", "SECRET", "PASSWORD", "KEY", "AUTH", "CREDENTIAL"]
        .iter()
        .any(|word| name.contains(word))
}

/// The name and the version of the kernel.
fn kernel() -> Option<String> {
    let out = if cfg!(windows) {
        Command::new("cmd").args(["/c", "ver"]).output().ok()?
    } else {
        Command::new("uname").arg("-sr").output().ok()?
    };
    let text = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    (!text.is_empty()).then_some(text)
}

/// The name of this computer.
fn host() -> Option<String> {
    if let Some(name) = env("COMPUTERNAME").or_else(|| env("HOSTNAME")) {
        return Some(name.to_string_lossy().into_owned());
    }
    let out = Command::new("hostname").output().ok()?;
    let name = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    (!name.is_empty()).then_some(name)
}

/// Removes private data from a text.
#[derive(Debug, Default)]
struct Redactor {
    /// The home directory, written as in the text.
    home: Vec<String>,
    user: Option<String>,
    host: Vec<String>,
    /// The values of variables that hold secrets.
    secrets: Vec<String>,
}

impl Redactor {
    fn from_env(d: &Doctor<'_>) -> Self {
        let mut home = Vec::new();
        let dirs = d
            .home
            .iter()
            .cloned()
            .chain(d.home.as_ref().and_then(|h| h.canonicalize().ok()));
        for dir in dirs {
            let text = dir.to_string_lossy().into_owned();
            let text = text.strip_prefix(r"\\?\").unwrap_or(&text).to_owned();
            home.push(text.replace('\\', "/"));
            home.push(text);
        }
        // The longest first, so that a short form does not break a long one.
        home.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
        home.dedup();
        let mut hosts = Vec::new();
        if let Some(name) = host() {
            if let Some((short, _)) = name.split_once('.') {
                hosts.push(short.to_owned());
            }
            hosts.insert(0, name);
        }
        let secrets = std::env::vars_os()
            .filter(|(name, _)| is_secret_name(&name.to_string_lossy()))
            .map(|(_, value)| value.to_string_lossy().into_owned())
            .collect();
        Self {
            home,
            user: env("USER")
                .or_else(|| env("USERNAME"))
                .map(|u| u.to_string_lossy().into_owned()),
            host: hosts,
            secrets,
        }
    }

    fn redact(&self, text: &str) -> String {
        let mut text = text.to_owned();
        for secret in self.secrets.iter().filter(|s| s.len() >= 8) {
            text = text.replace(secret.as_str(), "<hidden>");
        }
        text = clean_urls(&text);
        text = remove_tokens(&text);
        for home in self.home.iter().filter(|h| h.len() > 1) {
            text = text.replace(home.as_str(), "~");
        }
        for host in self.host.iter().filter(|h| h.len() > 1) {
            text = replace_word(&text, host, "<host>");
        }
        if let Some(user) = self.user.as_deref().filter(|u| u.len() > 1) {
            text = replace_word(&text, user, "<user>");
        }
        text
    }
}

/// Tell if `c` can be part of a name, so that a match next to it is not a
/// whole word.
fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '-'
}

/// Replace `word` where no name character is next to it.
fn replace_word(text: &str, word: &str, with: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find(word) {
        let before = rest[..at].chars().next_back();
        let after = rest[at + word.len()..].chars().next();
        out.push_str(&rest[..at]);
        if before.is_some_and(is_word) || after.is_some_and(is_word) {
            out.push_str(word);
        } else {
            out.push_str(with);
        }
        rest = &rest[at + word.len()..];
    }
    out.push_str(rest);
    out
}

/// Tell if `c` ends a URL in a text.
fn ends_url(c: char) -> bool {
    c.is_whitespace() || matches!(c, '"' | '\'' | '`' | '<' | '>' | '(' | ')' | ',')
}

/// Remove the user, the password, the query and the fragment of each URL.
fn clean_urls(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find("://") {
        let start = at + 3;
        out.push_str(&rest[..start]);
        let end = rest[start..]
            .find(ends_url)
            .map_or(rest.len(), |n| start + n);
        let url = &rest[start..end];
        let host_end = url.find('/').unwrap_or(url.len());
        let url = match url[..host_end].rfind('@') {
            Some(at) => &url[at + 1..],
            None => url,
        };
        let url = url.split(['?', '#']).next().unwrap_or(url);
        out.push_str(url);
        rest = &rest[end..];
    }
    out.push_str(rest);
    out
}

/// Replace the GitHub tokens and the AWS key IDs with `<token>`.
fn remove_tokens(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    loop {
        let next = GITHUB_TOKENS
            .iter()
            .map(|p| (p, 20, false))
            .chain(AWS_KEYS.iter().map(|p| (p, 16, true)))
            .filter_map(|(prefix, min, upper)| {
                rest.match_indices(prefix)
                    .find_map(|(at, _)| token_at(rest, at, prefix.len(), min, upper))
            })
            .min();
        let Some((at, end)) = next else {
            break;
        };
        out.push_str(&rest[..at]);
        out.push_str("<token>");
        rest = &rest[end..];
    }
    out.push_str(rest);
    out
}

/// The span of a token that starts at `at`, if one does: a whole word with
/// `min` or more characters after the prefix. AWS key IDs have only
/// upper-case letters and digits.
fn token_at(
    text: &str,
    at: usize,
    prefix: usize,
    min: usize,
    upper: bool,
) -> Option<(usize, usize)> {
    if text[..at].chars().next_back().is_some_and(is_word) {
        return None;
    }
    let body = &text[at + prefix..];
    let len = body
        .find(|c: char| {
            if upper {
                !(c.is_ascii_uppercase() || c.is_ascii_digit())
            } else {
                !(c.is_ascii_alphanumeric() || c == '_')
            }
        })
        .unwrap_or(body.len());
    (len >= min).then_some((at, at + prefix + len))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls_lose_credentials_and_queries() {
        assert_eq!(
            clean_urls("see https://me:pw@example.com/a/b?token=1#x and http://host/c"),
            "see https://example.com/a/b and http://host/c"
        );
        assert_eq!(
            clean_urls("git@github.com:a/b.git"),
            "git@github.com:a/b.git"
        );
        assert_eq!(clean_urls("(https://a.org/x?y)"), "(https://a.org/x)");
    }

    #[test]
    fn tokens_are_removed() {
        let github = format!("ghp_{}", "a1".repeat(18));
        let aws = "AKIAIOSFODNN7EXAMPLE";
        let text = format!("GH={github} key {aws} ghp_short not_ghp_{}", "b".repeat(30));
        assert_eq!(
            remove_tokens(&text),
            format!(
                "GH=<token> key <token> ghp_short not_ghp_{}",
                "b".repeat(30)
            )
        );
    }

    #[test]
    fn names_are_replaced_as_words() {
        assert_eq!(
            replace_word("alice at alice-mbp, malice, alice.", "alice", "<user>"),
            "<user> at alice-mbp, malice, <user>."
        );
    }

    #[test]
    fn the_redactor_hides_the_home_the_user_and_the_host() {
        let redactor = Redactor {
            home: vec!["/home/alice".to_owned()],
            user: Some("alice".to_owned()),
            host: vec!["box.lan".to_owned(), "box".to_owned()],
            secrets: vec!["s3cr3t-value".to_owned()],
        };
        let text = "/home/alice/.cache/zan on box.lan for alice, key s3cr3t-value, /srv/alice/x";
        assert_eq!(
            redactor.redact(text),
            "~/.cache/zan on <host> for <user>, key <hidden>, /srv/<user>/x"
        );
    }

    #[test]
    fn secret_names() {
        assert!(is_secret_name("GITHUB_TOKEN"));
        assert!(is_secret_name("LAKE_CACHE_KEY"));
        assert!(is_secret_name("aws_secret_access_key"));
        assert!(!is_secret_name("ZAN_CACHE_DIR"));
    }
}
