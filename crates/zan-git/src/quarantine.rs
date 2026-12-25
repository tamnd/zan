//! The check of a pack that another person made.

use std::fs;
use std::path::{Path, PathBuf};

use crate::error::Error;
use crate::git::Git;
use crate::repo::write;
use crate::rev::Rev;

/// A new repository that holds one pack only, to check the pack before it
/// goes into the store.
///
/// The caller writes the pack to [`Quarantine::pack`] and calls
/// [`Quarantine::check`]. The repository has no remote, no other objects
/// and no refs, so git cannot take an object from another place.
///
/// The check proves that the pack has the commit, each tree and each file
/// of it, and each commit of its history, as the pack of a revision in the
/// store has them. git makes the id of each object from its bytes. The
/// commit names the ids of its tree and its parents, and so on. So a pack
/// that passes has the same objects as the repository of the package,
/// whoever made it.
///
/// It does not prove more:
/// - the older commits in such a pack have no trees, and that is no error.
///   So `git index-pack --strict` is not possible: it wants each object
///   that some object in the pack names;
/// - the pack can have more objects, for example of tags. git never uses
///   them for the commit.
#[derive(Debug)]
pub struct Quarantine<'a> {
    git: &'a Git,
    dir: PathBuf,
    rev: &'a Rev,
}

impl<'a> Quarantine<'a> {
    /// Makes the repository in the new directory `dir`. The caller removes
    /// it.
    pub fn new(git: &'a Git, dir: &Path, rev: &'a Rev) -> Result<Self, Error> {
        fs::create_dir(dir).map_err(Error::io("create directory", dir))?;
        for sub in ["objects/info", "objects/pack", "refs"] {
            let path = dir.join(sub);
            fs::create_dir_all(&path).map_err(Error::io("create directory", &path))?;
        }
        write(&dir.join("HEAD"), "ref: refs/heads/main\n")?;
        let format = if rev.as_str().len() == 64 {
            "[core]\n\trepositoryformatversion = 1\n\tbare = true\n\
             [extensions]\n\tobjectformat = sha256\n"
        } else {
            "[core]\n\trepositoryformatversion = 0\n\tbare = true\n"
        };
        write(&dir.join("config"), format)?;
        Ok(Self {
            git,
            dir: dir.to_owned(),
            rev,
        })
    }

    /// Where the pack has to be.
    pub fn pack(&self) -> PathBuf {
        self.dir.join("objects/pack/pack-zan.pack")
    }

    /// Checks the pack and gives the path of its index, which git made from
    /// the pack.
    ///
    /// An error is [`Error::BadPack`] if git did not accept the pack.
    pub fn check(&self) -> Result<PathBuf, Error> {
        let rev = self.rev.as_str();
        let pack = self.pack();
        let idx = pack.with_extension("idx");
        // Reads each object, and checks the form of each one. Names such as
        // `.git` in a tree are an error here.
        let mut cmd = self.git.local();
        cmd.arg("--git-dir")
            .arg(&self.dir)
            .args(["index-pack", "--fsck-objects", "-o"])
            .args([&idx, &pack]);
        self.run(cmd, "index-pack")?;
        let kind = self.query("cat-file", &["cat-file", "-t", rev])?;
        if kind.trim_ascii() != b"commit" {
            return Err(Error::BadPack {
                rev: rev.to_owned(),
                op: "cat-file",
                stderr: format!("{rev} is not a commit"),
            });
        }
        // Reads each tree of the commit and looks up each file.
        self.query("rev-list", &["rev-list", "--objects", "--no-walk", rev])?;
        // Reads each commit of the history.
        self.query("rev-list", &["rev-list", "--count", rev])?;
        Ok(idx)
    }

    /// The files of the commit that are pointers of Git LFS. Their content
    /// is on another server, so the pack does not have it.
    ///
    /// Call this after [`Quarantine::check`]: git reads the pack with its
    /// index.
    pub fn lfs_pointers(&self) -> Result<Vec<String>, Error> {
        let rev = self.rev.as_str();
        let mut cmd = self.git.local();
        cmd.arg("--git-dir").arg(&self.dir);
        cmd.args(["grep", "--no-color", "-z", "-l", "-E", "--all-match"]);
        for line in [
            "^version https://git-lfs\\.github\\.com/spec/v1$",
            "^oid sha256:[0-9a-f]{64}$",
            "^size [0-9]+$",
        ] {
            cmd.args(["-e", line]);
        }
        cmd.arg(rev);
        let out = match self.git.run(cmd, "grep", None) {
            Ok(out) => out.stdout,
            // No file has the lines.
            Err(Error::Git {
                status: Some(1), ..
            }) => return Ok(Vec::new()),
            Err(e) => return Err(e),
        };
        // Each item is `<rev>:<path>`.
        let start = rev.len() + 1;
        Ok(out
            .split(|&b| b == 0)
            .filter_map(|item| item.get(start..))
            .map(|path| String::from_utf8_lossy(path).into_owned())
            .collect())
    }

    /// Runs git in the repository and gives its output.
    fn query(&self, op: &'static str, args: &[&str]) -> Result<Vec<u8>, Error> {
        let mut cmd = self.git.local();
        cmd.arg("--git-dir").arg(&self.dir).args(args);
        self.run(cmd, op)
    }

    fn run(&self, cmd: std::process::Command, op: &'static str) -> Result<Vec<u8>, Error> {
        match self.git.run(cmd, op, None) {
            Ok(out) => Ok(out.stdout),
            Err(Error::Git { op, stderr, .. }) => Err(Error::BadPack {
                rev: self.rev.to_string(),
                op,
                stderr,
            }),
            Err(e) => Err(e),
        }
    }
}
