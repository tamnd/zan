//! A small reader and writer for git config files.
//!
//! zan reads the config files that it or `git init` wrote, and the
//! `remote.origin.url` that `git remote set-url` writes. The reader knows
//! sections, subsections, quotes, escapes and comments. It does not follow
//! `include` and does not join lines that end with `\`.

/// One `key = value` line, with its section.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Entry {
    /// The section, in lower case, for example `remote`.
    pub(crate) section: String,
    /// The subsection as written, for example `origin`, or empty.
    pub(crate) sub: String,
    /// The key, in lower case, for example `url`.
    pub(crate) key: String,
    /// The value, with quotes and escapes removed. A key with no `=` is
    /// `true`.
    pub(crate) value: String,
}

/// Reads all entries of a config file, in order.
pub(crate) fn parse(text: &str) -> Vec<Entry> {
    let mut out = Vec::new();
    let mut section = String::new();
    let mut sub = String::new();
    for line in text.lines() {
        let line = line.trim_start();
        if line.starts_with('#') || line.starts_with(';') || line.is_empty() {
            continue;
        }
        if let Some(rest) = line.strip_prefix('[') {
            let Some(end) = rest.find(']') else { continue };
            let head = &rest[..end];
            if let Some(q) = head.find('"') {
                section = head[..q].trim().to_ascii_lowercase();
                sub = unquote(&head[q..]);
            } else {
                // The old form `[section.sub]`.
                let (s, b) = head.split_once('.').unwrap_or((head, ""));
                section = s.trim().to_ascii_lowercase();
                b.trim().clone_into(&mut sub);
            }
            continue;
        }
        let (key, value) = match line.find('=') {
            Some(eq) => (&line[..eq], unquote(&line[eq + 1..])),
            None => (strip_comment(line), "true".to_owned()),
        };
        out.push(Entry {
            section: section.clone(),
            sub: sub.clone(),
            key: key.trim().to_ascii_lowercase(),
            value,
        });
    }
    out
}

/// The last value of `section.sub.key`, as git gives it.
pub(crate) fn get(entries: &[Entry], section: &str, sub: &str, key: &str) -> Option<String> {
    entries
        .iter()
        .rev()
        .find(|e| e.section == section && e.sub == sub && e.key == key)
        .map(|e| e.value.clone())
}

fn strip_comment(text: &str) -> &str {
    text.find(['#', ';']).map_or(text, |i| &text[..i]).trim()
}

/// Removes quotes and escapes and a comment from a value.
fn unquote(text: &str) -> String {
    let mut out = String::new();
    let mut quoted = false;
    let mut chars = text.trim().chars();
    // Spaces outside quotes at the end of a value are dropped.
    let mut pending = String::new();
    while let Some(c) = chars.next() {
        match c {
            '"' => {
                out.push_str(&pending);
                pending.clear();
                quoted = !quoted;
            }
            '\\' => {
                out.push_str(&pending);
                pending.clear();
                match chars.next() {
                    Some('n') => out.push('\n'),
                    Some('t') => out.push('\t'),
                    Some('b') => out.push('\u{8}'),
                    Some(c) => out.push(c),
                    None => {}
                }
            }
            '#' | ';' if !quoted => break,
            c if c.is_whitespace() && !quoted => pending.push(c),
            c => {
                out.push_str(&pending);
                pending.clear();
                out.push(c);
            }
        }
    }
    out
}

/// A value in quotes, with `\` and `"` escaped. The caller checks that the
/// value has no line break.
pub(crate) fn quote(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for c in value.chars() {
        if c == '\\' || c == '"' {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_what_git_writes() {
        let text = "[core]\n\trepositoryformatversion = 0\n\tfilemode = true\n\tbare\n\
                    [remote \"origin\"]\n\turl = https://github.com/a/b # note\n\
                    [zan]\n\turl = \"a \\\"b\\\" \\\\c ; d\"\n\
                    [Remote.Other]\n\tURL = x\n";
        let e = parse(text);
        assert_eq!(get(&e, "core", "", "filemode").as_deref(), Some("true"));
        assert_eq!(get(&e, "core", "", "bare").as_deref(), Some("true"));
        assert_eq!(
            get(&e, "remote", "origin", "url").as_deref(),
            Some("https://github.com/a/b")
        );
        assert_eq!(
            get(&e, "zan", "", "url").as_deref(),
            Some("a \"b\" \\c ; d")
        );
        assert_eq!(get(&e, "remote", "Other", "url").as_deref(), Some("x"));
        assert_eq!(get(&e, "remote", "origin", "fetch"), None);
    }

    #[test]
    fn quote_and_parse_give_the_value_back() {
        for value in ["https://h/a", "a b", "a\"b\\c#d;e", " lead", "C:\\x\\y"] {
            let text = format!("[remote \"origin\"]\n\turl = {}\n", quote(value));
            let e = parse(&text);
            assert_eq!(get(&e, "remote", "origin", "url").as_deref(), Some(value));
        }
    }

    #[test]
    fn the_last_value_wins() {
        let e = parse("[a]\nk = 1\n[a]\nk = 2\n");
        assert_eq!(get(&e, "a", "", "k").as_deref(), Some("2"));
    }
}
