//! Saved refs of remotes in `<store>/index-v1/refs/`, for `--offline`.
//!
//! Each `git ls-remote` that a remote answers writes one file. With
//! `--offline`, zan reads the file and does not ask the remote.
//!
//! The file has `HEAD`, the branches and the tags, in the format of
//! `git ls-remote`. It does not have the other refs, for example the pull
//! requests, which are 99% of the refs of Mathlib, unless a command asked
//! for all refs ([`Repo::ls_remote_all`]). The last line has the number of
//! the ref lines, so a file that is cut is not valid.
//!
//! A file whose first line is `zan-refs 2` has no `HEAD`, because zan did
//! not ask for it ([`RemoteRefs::head_unknown`]). zan 0.0.9 and older read
//! such a file as no file, so they do not take the missing `HEAD` as a
//! remote with no default branch. An answer with no `HEAD` takes the
//! place of a file with `HEAD`: zan keeps no `HEAD` whose age it cannot
//! tell.
//!
//! [`Repo::ls_remote_all`]: crate::Repo::ls_remote_all
//!
//! ```text
//! zan-refs 1
//! url https://github.com/o/p
//! time 1798000000
//! ref: refs/heads/main<TAB>HEAD
//! 1111111111111111111111111111111111111111<TAB>refs/heads/main
//! end 2
//! ```
//!
//! The file name is the BLAKE3 hash of the normalized URL and the user name
//! of the URL, because a server can give each user other refs. The file has
//! no user name and no password. A file that zan cannot read counts as no
//! file.

use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::error::Error;
use crate::git::Git;
use crate::repo::RemoteRefs;
use crate::url::{RemoteUrl, Scheme};

/// The first line of a file with `HEAD`.
const FORMAT: &str = "zan-refs 1";

/// The first line of a file with no `HEAD`.
const FORMAT_NO_HEAD: &str = "zan-refs 2";

/// The saved refs of one URL.
#[derive(Debug, Clone)]
pub(crate) struct SavedRefs {
    path: PathBuf,
    url: String,
}

impl SavedRefs {
    /// The file for `url` in `dir`. `None` for a path on the disk, because
    /// git reads that remote with no network.
    pub(crate) fn new(dir: &Path, url: &RemoteUrl) -> Option<Self> {
        if url.scheme() == Scheme::File {
            return None;
        }
        let mut hash = blake3::Hasher::new();
        hash.update(url.normalized().as_bytes());
        hash.update(b"\n");
        hash.update(url.user().unwrap_or("").as_bytes());
        Some(Self {
            path: dir.join(hash.finalize().to_hex().as_str()),
            url: url.normalized().to_owned(),
        })
    }

    /// Reads the file, with any age.
    pub(crate) fn read(&self) -> Option<RemoteRefs> {
        parse(&fs::read_to_string(&self.path).ok()?, &self.url)
    }

    /// Writes the file. The command that asked the remote has its answer,
    /// so a failure here does not stop it: only a later `--offline` run
    /// does not have the refs.
    pub(crate) fn write(&self, refs: &RemoteRefs) {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        if let Some(dir) = self.path.parent()
            && fs::create_dir_all(dir).is_ok()
        {
            let _ = zan_fs::write_atomic(&self.path, render(&self.url, now, refs).as_bytes());
        }
    }
}

/// `git ls-remote --symref` with `args`, in the repository `git_dir`. The
/// name of the remote is `origin`.
pub(crate) fn list(
    git: &Git,
    git_dir: &Path,
    from: &RemoteUrl,
    args: &[&str],
) -> Result<RemoteRefs, Error> {
    let mut cmd = git.remote(from);
    cmd.arg("--git-dir")
        .arg(git_dir)
        .args(["ls-remote", "--symref"])
        .args(args);
    let output = git.run(cmd, "ls-remote", Some(from))?;
    Ok(RemoteRefs::parse(&String::from_utf8_lossy(&output.stdout)))
}

/// `HEAD`, the branches and the tags of `from`.
///
/// zan asks for `HEAD` and for the branches and tags in two requests at
/// the same time. With `--heads` and `--tags`, the server sends only those
/// refs: for Mathlib, 35 KB in place of 3 MB with the pull requests. The
/// request for `HEAD` is not filtered on the server, because `ls-remote`
/// matches a name against the end of each ref name. So that request still
/// gets all refs, and zan keeps only `HEAD`. For `ssh`, one
/// request gets all refs, because each connection can ask the user for a
/// touch of a security key.
pub(crate) fn branches_and_tags(
    git: &Git,
    git_dir: &Path,
    from: &RemoteUrl,
) -> Result<RemoteRefs, Error> {
    if git.asked(from).scheme() == Scheme::Ssh {
        let mut out = list(git, git_dir, from, &["origin"])?;
        out.refs.retain(|r| {
            r.name == "HEAD"
                || r.name.starts_with("refs/heads/")
                || r.name.starts_with("refs/tags/")
        });
        return Ok(out);
    }
    let (head, refs) = thread::scope(|scope| {
        let head = scope.spawn(|| list(git, git_dir, from, &["origin", "HEAD"]));
        let refs = list(git, git_dir, from, &["--heads", "--tags", "origin"]);
        let head = head
            .join()
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic));
        (head, refs)
    });
    let mut out = head?;
    // `origin HEAD` also gives a ref such as `refs/remotes/origin/HEAD`.
    out.refs.retain(|r| r.name == "HEAD");
    out.refs.extend(refs?.refs);
    Ok(out)
}

/// The branches and the tags of `from`, as [`branches_and_tags`] gives
/// them, with no `HEAD`. For `ssh`, the one request gets `HEAD` too, so
/// this is [`branches_and_tags`].
pub(crate) fn branches_and_tags_no_head(
    git: &Git,
    git_dir: &Path,
    from: &RemoteUrl,
) -> Result<RemoteRefs, Error> {
    if git.asked(from).scheme() == Scheme::Ssh {
        return branches_and_tags(git, git_dir, from);
    }
    let mut out = list(git, git_dir, from, &["--heads", "--tags", "origin"])?;
    out.head = None;
    out.head_unknown = true;
    Ok(out)
}

fn render(url: &str, time: u64, refs: &RemoteRefs) -> String {
    let mut lines = Vec::new();
    if let Some(head) = &refs.head {
        lines.push(format!("ref: {head}\tHEAD"));
    }
    for r in &refs.refs {
        lines.push(format!("{}\t{}", r.oid, r.name));
        if let Some(peeled) = &r.peeled {
            lines.push(format!("{peeled}\t{}^{{}}", r.name));
        }
    }
    let format = if refs.head_unknown {
        FORMAT_NO_HEAD
    } else {
        FORMAT
    };
    let mut out = format!("{format}\nurl {url}\ntime {time}\n");
    for line in &lines {
        out.push_str(line);
        out.push('\n');
    }
    let _ = writeln!(out, "end {}", lines.len());
    out
}

fn parse(text: &str, url: &str) -> Option<RemoteRefs> {
    let (head_unknown, rest) = match text.strip_prefix(FORMAT) {
        Some(rest) => (false, rest),
        None => (true, text.strip_prefix(FORMAT_NO_HEAD)?),
    };
    let rest = rest.strip_prefix("\nurl ")?;
    let (saved_url, rest) = rest.split_once('\n')?;
    let (time, rest) = rest.strip_prefix("time ")?.split_once('\n')?;
    let time = time.parse().ok()?;
    let at = rest.rfind("end ")?;
    let (lines, end) = rest.split_at(at);
    let count: usize = end.strip_prefix("end ")?.strip_suffix('\n')?.parse().ok()?;
    if saved_url != url || lines.lines().count() != count {
        return None;
    }
    if !lines.is_empty() && !lines.ends_with('\n') {
        return None;
    }
    let mut refs = RemoteRefs::parse(lines);
    if head_unknown && (refs.head.is_some() || refs.refs.iter().any(|r| r.name == "HEAD")) {
        return None;
    }
    refs.saved = Some(time);
    refs.head_unknown = head_unknown;
    Some(refs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::url::Origin;

    fn url(text: &str) -> RemoteUrl {
        RemoteUrl::parse(text, Origin::User).unwrap()
    }

    fn some_refs() -> RemoteRefs {
        let one = "1".repeat(40);
        let two = "2".repeat(40);
        RemoteRefs::parse(&format!(
            "ref: refs/heads/main\tHEAD\n{one}\tHEAD\n{one}\trefs/heads/main\n\
             {two}\trefs/pull/7/head\n{two}\trefs/tags/v1\n{one}\trefs/tags/v1^{{}}\n"
        ))
    }

    #[test]
    fn a_file_has_the_refs_and_their_time() {
        let dir = tempfile::tempdir().unwrap();
        let saved = SavedRefs::new(&dir.path().join("refs"), &url("https://h/a")).unwrap();
        assert_eq!(saved.read(), None);
        saved.write(&some_refs());
        let got = saved.read().unwrap();
        assert!(got.saved.unwrap() > 1_700_000_000);
        let mut want = some_refs();
        want.saved = got.saved;
        assert_eq!(got, want);
        // A remote with no refs is an answer too.
        saved.write(&RemoteRefs::default());
        assert_eq!(saved.read().unwrap().refs, []);
    }

    #[test]
    fn a_bad_file_is_no_answer() {
        let good = render("https://h/a", 5, &some_refs());
        assert!(parse(&good, "https://h/a").is_some());
        assert_eq!(parse(&good, "https://h/b"), None);
        for at in 0..good.len() {
            assert_eq!(parse(&good[..at], "https://h/a"), None, "{at}");
        }
        let line = format!("{}\trefs/tags/v1\n", "2".repeat(40));
        assert_eq!(parse(&good.replace(&line, ""), "https://h/a"), None);
        assert_eq!(
            parse(&good.replace("time 5", "time x"), "https://h/a"),
            None
        );
        assert_eq!(
            parse(&good.replace("refs 1", "refs 3"), "https://h/a"),
            None
        );
        // A file with no `HEAD` cannot have a `HEAD` line.
        assert_eq!(
            parse(&good.replace("refs 1", "refs 2"), "https://h/a"),
            None
        );
    }

    #[test]
    fn a_file_tells_that_it_has_no_head() {
        let dir = tempfile::tempdir().unwrap();
        let saved = SavedRefs::new(dir.path(), &url("https://h/a")).unwrap();
        let mut refs = some_refs();
        refs.head = None;
        refs.refs.retain(|r| r.name != "HEAD");
        refs.head_unknown = true;
        saved.write(&refs);
        let text = fs::read_to_string(&saved.path).unwrap();
        assert!(text.starts_with("zan-refs 2\n"), "{text}");
        let mut got = saved.read().unwrap();
        assert!(got.saved.take().is_some());
        assert_eq!(got, refs);
        // An answer with `HEAD` takes the place of the file.
        saved.write(&some_refs());
        assert!(!saved.read().unwrap().head_unknown);
    }

    #[test]
    fn each_user_has_a_file_with_no_secret() {
        let dir = tempfile::tempdir().unwrap();
        let file = |text: &str| SavedRefs::new(dir.path(), &url(text)).unwrap();
        let path = |text: &str| file(text).path;
        let me = "https://me:secret@h/a";
        assert_ne!(path(me), path("https://h/a"));
        assert_ne!(path(me), path("https://you:secret@h/a"));
        assert_eq!(path(me), path("https://me:other@h/a.git"));
        assert_ne!(path("git@host:a"), path("me@host:a"));
        assert_eq!(path("git@host:a"), path("ssh://git@host/a"));
        file(me).write(&some_refs());
        let text = fs::read_to_string(path(me)).unwrap();
        assert!(text.contains("url https://h/a\n"), "{text}");
        assert!(!text.contains("secret") && !text.contains("me:"), "{text}");
        assert!(SavedRefs::new(dir.path(), &url("file:///a")).is_none());
    }
}
