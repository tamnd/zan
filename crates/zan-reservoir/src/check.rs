//! Checks for the values in a Reservoir answer.
//!
//! The answer comes from the network, so zan checks each value before it
//! can reach `git` or a path. Each check gives the reason for a failure.

/// The longest text that zan accepts for a name, a branch or a tag.
const MAX_NAME: usize = 255;

/// The longest URL that zan accepts.
const MAX_URL: usize = 2048;

/// A package name that zan can use as one directory name, as Lake does
/// with `.lake/packages/<name>`.
///
/// ```
/// use zan_reservoir::check::dir_name;
///
/// assert!(dir_name("batteries").is_ok());
/// assert!(dir_name("«my pkg»").is_ok());
/// assert!(dir_name("..").is_err());
/// assert!(dir_name("a/b").is_err());
/// ```
pub fn dir_name(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("the name is empty".to_owned());
    }
    if name.len() > MAX_NAME {
        return Err(format!("the name is longer than {MAX_NAME} bytes"));
    }
    if name == "." || name == ".." {
        return Err(format!("`{name}` is not a directory name"));
    }
    if let Some(c) = name.chars().find(|&c| {
        c.is_control() || matches!(c, '/' | '\\' | ':' | '<' | '>' | '"' | '|' | '?' | '*')
    }) {
        return Err(format!("the name has the character {c:?}"));
    }
    if name.ends_with(['.', ' ']) {
        return Err("the name ends with a dot or a space".to_owned());
    }
    Ok(())
}

/// A plain text such as a full name or a date: not too long, and with no
/// control characters.
pub(crate) fn text(value: &str, max: usize) -> Result<(), String> {
    if value.len() > max {
        return Err(format!("the text is longer than {max} bytes"));
    }
    if let Some(c) = value.chars().find(|c| c.is_control()) {
        return Err(format!("the text has the character {c:?}"));
    }
    Ok(())
}

/// A Git URL from Reservoir. It must be HTTPS, with no user name or
/// password, and with only printable ASCII and no spaces.
///
/// ```
/// use zan_reservoir::check::https_url;
///
/// assert!(https_url("https://github.com/leanprover-community/batteries").is_ok());
/// assert!(https_url("http://github.com/a/b").is_err());
/// assert!(https_url("https://user@github.com/a/b").is_err());
/// assert!(https_url("ext::sh -c touch% /tmp/x").is_err());
/// ```
pub fn https_url(url: &str) -> Result<(), String> {
    if url.len() > MAX_URL {
        return Err(format!("the URL is longer than {MAX_URL} bytes"));
    }
    if let Some(c) = url.chars().find(|&c| {
        !c.is_ascii_graphic() || matches!(c, '"' | '<' | '>' | '\\' | '^' | '`' | '{' | '|' | '}')
    }) {
        return Err(format!("the URL has the character {c:?}"));
    }
    let Some(rest) = url.strip_prefix("https://") else {
        return Err("the URL does not start with https://".to_owned());
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    if authority.contains('@') {
        return Err("the URL has a user name or a password".to_owned());
    }
    let (host, port) = match authority.rsplit_once(':') {
        Some((host, port)) => (host, Some(port)),
        None => (authority, None),
    };
    let host_ok = !host.is_empty()
        && !host.starts_with(['-', '.'])
        && host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.');
    if !host_ok {
        return Err(format!("`{host}` is not a host name"));
    }
    if let Some(port) = port
        && (port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()))
    {
        return Err(format!("`{port}` is not a port"));
    }
    Ok(())
}

/// A full Git commit hash: 40 or 64 lowercase hex digits.
///
/// ```
/// use zan_reservoir::check::commit;
///
/// assert!(commit("c10f854c9b9a25b59f38fb7c358cfac0b3ef2d39").is_ok());
/// assert!(commit("main").is_err());
/// ```
pub fn commit(rev: &str) -> Result<(), String> {
    let hex = rev
        .bytes()
        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    if hex && (rev.len() == 40 || rev.len() == 64) {
        Ok(())
    } else {
        Err(format!("`{}` is not a full commit hash", shorten(rev)))
    }
}

/// A branch or a tag name that `git check-ref-format --branch` accepts,
/// and that does not start with `-`, so that Git cannot read it as an
/// option.
///
/// ```
/// use zan_reservoir::check::ref_name;
///
/// assert!(ref_name("main").is_ok());
/// assert!(ref_name("v4.38.0-rc2").is_ok());
/// assert!(ref_name("--upload-pack=x").is_err());
/// assert!(ref_name("a..b").is_err());
/// ```
pub fn ref_name(name: &str) -> Result<(), String> {
    let fail = |why: &str| Err(format!("`{}` is not a Git ref name: {why}", shorten(name)));
    if name.is_empty() {
        return fail("it is empty");
    }
    if name.len() > MAX_NAME {
        return fail("it is too long");
    }
    if name.starts_with('-') {
        return fail("it starts with `-`");
    }
    if name == "@" || name.contains("@{") || name.contains("..") || name.contains("//") {
        return fail("it has `@`, `@{`, `..` or `//`");
    }
    if let Some(c) = name
        .chars()
        .find(|&c| c.is_control() || matches!(c, ' ' | '~' | '^' | ':' | '?' | '*' | '[' | '\\'))
    {
        return fail(&format!("it has the character {c:?}"));
    }
    if name.starts_with('/') || name.ends_with('/') || name.ends_with('.') {
        return fail("it starts or ends with `/`, or ends with `.`");
    }
    for part in name.split('/') {
        if part.starts_with('.') || part.strip_suffix(".lock").is_some() {
            return fail("a part starts with `.` or ends with `.lock`");
        }
    }
    Ok(())
}

/// A directory in a repository: relative, with `/` between the parts,
/// and with no `.` or `..` part.
///
/// ```
/// use zan_reservoir::check::sub_dir;
///
/// assert!(sub_dir("lean/Pkg").is_ok());
/// assert!(sub_dir("../x").is_err());
/// assert!(sub_dir("/etc").is_err());
/// ```
pub fn sub_dir(dir: &str) -> Result<(), String> {
    if dir.is_empty() || dir.starts_with('/') {
        return Err(format!("`{}` is not a relative path", shorten(dir)));
    }
    for part in dir.split('/') {
        if part.is_empty() || part == "." || part == ".." {
            return Err(format!("`{}` has an empty, `.` or `..` part", shorten(dir)));
        }
        dir_name(part).map_err(|e| format!("`{}`: {e}", shorten(dir)))?;
    }
    Ok(())
}

/// A version such as `0.0.0` or `4.38.0-rc2`: ASCII letters, digits and
/// `.-+`, and a digit first.
pub(crate) fn version(ver: &str) -> Result<(), String> {
    let ok = ver.len() <= 128
        && ver.starts_with(|c: char| c.is_ascii_digit())
        && ver
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'+'));
    if ok {
        Ok(())
    } else {
        Err(format!("`{}` is not a version", shorten(ver)))
    }
}

/// A toolchain name such as `leanprover/lean4:v4.38.0-rc2`.
pub(crate) fn toolchain(name: &str) -> Result<(), String> {
    let ok = !name.is_empty()
        && name.len() <= MAX_NAME
        && !name.starts_with('-')
        && name.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'/' | b':' | b'+' | b'-')
        });
    if ok {
        Ok(())
    } else {
        Err(format!("`{}` is not a toolchain name", shorten(name)))
    }
}

/// The first 80 characters of a value, for an error message.
fn shorten(value: &str) -> String {
    let mut out: String = value
        .chars()
        .take(80)
        .flat_map(char::escape_debug)
        .collect();
    if value.chars().count() > 80 {
        out.push_str("...");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dir_names() {
        for good in ["batteries", "Cli", "lean4-cli", "«a b»", ".hidden"] {
            assert!(dir_name(good).is_ok(), "{good}");
        }
        for bad in [
            "",
            ".",
            "..",
            "a/b",
            "a\\b",
            "c:",
            "a\0",
            "a\n",
            "x.",
            "x ",
            &"a".repeat(256),
        ] {
            assert!(dir_name(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn urls() {
        for good in [
            "https://github.com/leanprover-community/mathlib4",
            "https://git.example.org:8443/a/b.git",
            "https://h/p?q=1",
        ] {
            assert!(https_url(good).is_ok(), "{good}");
        }
        for bad in [
            "http://github.com/a",
            "git://github.com/a",
            "ssh://git@github.com/a",
            "file:///etc",
            "ext::sh",
            "-uhttps://x",
            "https://",
            "https://a:b@h/x",
            "https://h/a b",
            "https://h/a\nb",
            "https://-h/x",
            "https://h:x/y",
            "https://h/{x}",
            &format!("https://h/{}", "a".repeat(2048)),
        ] {
            assert!(https_url(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn commits() {
        assert!(commit(&"a".repeat(64)).is_ok());
        for bad in ["", "abc", &"A".repeat(40), &"g".repeat(40), &"a".repeat(41)] {
            assert!(commit(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn ref_names() {
        for good in ["main", "v1.0", "release/4.x", "nightly-testing", "a@b"] {
            assert!(ref_name(good).is_ok(), "{good}");
        }
        for bad in [
            "",
            "-x",
            "@",
            "a@{1}",
            "a..b",
            "a//b",
            "a b",
            "a~1",
            "a^",
            "a:b",
            "a?",
            "a*",
            "a[",
            "a\\b",
            "/a",
            "a/",
            "a.",
            ".a",
            "a/.b",
            "a.lock",
            "a/b.lock/c",
            "a\u{7f}",
        ] {
            assert!(ref_name(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn sub_dirs() {
        assert!(sub_dir("a").is_ok());
        assert!(sub_dir("a/b/c").is_ok());
        for bad in [
            "", "/a", "a/../b", "./a", "a//b", "a/", "..", "a\\..\\b", "c:/x",
        ] {
            assert!(sub_dir(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn versions_and_toolchains() {
        for good in ["0.0.0", "4.38.0-rc2", "1.2.3+build.1"] {
            assert!(version(good).is_ok(), "{good}");
        }
        for bad in ["", "v1", "1 2", "1/2"] {
            assert!(version(bad).is_err(), "{bad:?}");
        }
        for good in [
            "leanprover/lean4:v4.38.0-rc2",
            "leanprover/lean4:nightly-2026-12-01",
            "stable",
        ] {
            assert!(toolchain(good).is_ok(), "{good}");
        }
        for bad in ["", "-x", "a b", "a\n", "a;b"] {
            assert!(toolchain(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn long_values_are_shortened() {
        let e = commit(&"z".repeat(200)).unwrap_err();
        assert!(e.len() < 120, "{e}");
        assert!(e.contains("..."));
        assert_eq!(shorten("a\nb"), "a\\nb");
    }
}
