//! The pack of each revision, in `git-v1/<id>/zan-packs/`.
//!
//! A package checkout gets the pack of its revision as a hard link, or as
//! a copy when a link is not possible. The package then has all the
//! objects that it needs, and it does not need the store.

use std::collections::HashSet;
use std::fmt::Write as _;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::Stdio;

use zan_fs::{LinkMode, LockFile, LockOptions, crash_point};
use zan_store::Store;

use crate::error::Error;
use crate::lock::RepoLock;
use crate::repo::{BUCKET, GitStore, Repo, unique};
use crate::rev::Rev;

/// The directory of the packs in a store repository.
pub const PACKS: &str = "zan-packs";

/// The directory of the store trees in a store repository: one checked-out
/// tree for each revision, which checkouts copy on Unix. A tree goes with
/// the pack of its revision.
pub const TREES: &str = "zan-trees";

/// The number of threads of `git pack-objects`. zan checks out many
/// packages at the same time, so each pack gets only a few.
pub const PACK_THREADS: u32 = 2;

/// The start of an index file of version 2.
const IDX_HEADER: [u8; 8] = [0xff, b't', b'O', b'c', 0, 0, 0, 2];

/// The size of the fan-out table of an index file.
const FANOUT: usize = 256 * 4;

/// The three files of the pack of one revision.
#[derive(Debug)]
pub(crate) struct RevPack {
    /// `<rev>.pack`.
    pack: PathBuf,
    /// `<rev>.idx`.
    idx: PathBuf,
    /// `<rev>.tags`: lines `<id> refs/tags/<name>`, as in `packed-refs`.
    tags: PathBuf,
    /// The checksum at the end of the pack, in hex. git names a pack
    /// `pack-<checksum>.pack`.
    name: String,
}

impl RevPack {
    /// The pack file.
    pub(crate) fn path(&self) -> &Path {
        &self.pack
    }
}

/// What [`remove_unused_packs`] removed, or would remove in a dry run.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RemovedPacks {
    /// The number of packs.
    pub packs: u64,
    /// The disk bytes of the removed pack files.
    pub bytes: u64,
    /// The number of store trees.
    pub trees: u64,
    /// The disk bytes of the removed store trees.
    pub tree_bytes: u64,
}

impl Repo<'_> {
    /// The pack of `rev` in the store, if it is complete. The check is
    /// cheap: the three files exist, and the checksum at the end of the
    /// pack is the one that the index names. The caller holds the lock.
    pub(crate) fn rev_pack(&self, rev: &Rev) -> Option<RevPack> {
        let (pack, idx, tags) = self.pack_paths(rev);
        if !tags.is_file() {
            return None;
        }
        let name = pack_name(&pack, &idx, rev.as_str().len() / 2).ok()??;
        Some(RevPack {
            pack,
            idx,
            tags,
            name,
        })
    }

    fn pack_paths(&self, rev: &Rev) -> (PathBuf, PathBuf, PathBuf) {
        let dir = self.path().join(PACKS);
        (
            dir.join(format!("{rev}.pack")),
            dir.join(format!("{rev}.idx")),
            dir.join(format!("{rev}.tags")),
        )
    }

    /// The commits of the history of `rev`, one id on each line. The store
    /// has all commits after a fetch, so git needs no network for this, and
    /// zan can get the list while git reads the files of `rev`. For Mathlib
    /// the list has 37 000 commits and takes about 1 second.
    pub(crate) fn history(&self, rev: &Rev) -> Result<Vec<u8>, Error> {
        let git = self.store().git();
        let mut cmd = git.local();
        cmd.arg("--git-dir")
            .arg(self.path())
            .args(["rev-list", rev.as_str()]);
        Ok(git.run(cmd, "rev-list", None)?.stdout)
    }

    /// Makes the pack of `rev`: all objects of the commit, the commits in
    /// `history`, and the tags that point into these with their tag
    /// objects. The store must have the objects of the commit, for example
    /// after a checkout of it. The caller holds the lock.
    ///
    /// The tags are the tags that the store had when zan made the pack. A
    /// tag that upstream adds or moves later is not in the pack. A tag
    /// whose object is not in the pack is left out, so each tag in a
    /// package points to an object that the package has.
    ///
    /// zan makes the files in `tmp/`, syncs them, makes them read-only
    /// and renames them into place: the tags, the pack, then the index. A
    /// crash leaves no index or an index that does not match the pack, and
    /// [`Repo::rev_pack`] does not take that as a pack.
    pub(crate) fn build_pack(
        &self,
        rev: &Rev,
        history: &[u8],
        lock: &RepoLock,
    ) -> Result<RevPack, Error> {
        let staging = self
            .store()
            .tmp_dir()
            .join(format!("git-{}-pack-{}", self.id(), unique()));
        fs::create_dir_all(&staging).map_err(Error::io("create directory", &staging))?;
        let result = self.build_pack_in(rev, history, &staging, lock);
        let _ = zan_store::remove_tree(&staging);
        result
    }

    /// Removes the pack of `rev` from the store, if it is there. The index
    /// goes first, so no part of the pack looks complete. The caller holds
    /// the lock.
    pub(crate) fn remove_rev_pack(&self, rev: &Rev) -> Result<(), Error> {
        let (pack, idx, tags) = self.pack_paths(rev);
        for old in [&idx, &pack, &tags] {
            zan_store::remove_tree(old).map_err(Error::io("remove", old))?;
            crash_point("git-pack-removed");
        }
        Ok(())
    }

    fn build_pack_in(
        &self,
        rev: &Rev,
        history: &[u8],
        staging: &Path,
        lock: &RepoLock,
    ) -> Result<RevPack, Error> {
        let git = self.store().git();
        // The HEAD of the store names a branch that does not exist. With
        // such a HEAD, git pack-objects looks for the name `HEAD` in all
        // places for refs once for each object. For Mathlib that is 48 000
        // objects and 600 000 failed file lookups: 1.5 seconds more on a
        // quiet machine and 5 seconds on a busy one. A detached HEAD stops
        // this. Nothing in the store reads HEAD.
        let mut head = git.local();
        head.arg("--git-dir").arg(self.path()).args([
            "update-ref",
            "--no-deref",
            "HEAD",
            rev.as_str(),
        ]);
        git.run_locked(head, "update-ref", None, lock)?;
        // The objects of the commit, with their paths, which help git find
        // deltas. Then all commits of the history, with no trees.
        let mut cmd = git.local();
        cmd.arg("--git-dir").arg(self.path()).args([
            "rev-list",
            "--objects",
            "--no-walk",
            rev.as_str(),
        ]);
        let mut list = git.run(cmd, "rev-list", None)?.stdout;
        list.extend_from_slice(history);
        let list_file = staging.join("objects");
        fs::write(&list_file, &list).map_err(Error::io("write", &list_file))?;
        let input = File::open(&list_file).map_err(Error::io("open", &list_file))?;
        let mut cmd = git.local();
        cmd.arg("-c")
            .arg(format!("pack.threads={PACK_THREADS}"))
            .args(["-c", "pack.writeReverseIndex=false", "--git-dir"])
            .arg(self.path())
            .args(["pack-objects", "-q", "--delta-base-offset", "--include-tag"])
            .arg(staging.join("p"));
        let out = git.run_with_stdin(cmd, "pack-objects", None, Stdio::from(input))?;
        let name = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        if name.is_empty() || !name.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(Error::Git {
                op: "pack-objects",
                url: None,
                status: Some(0),
                stderr: format!("git pack-objects gave `{name}` and not the name of a pack"),
            });
        }
        let new_pack = staging.join(format!("p-{name}.pack"));
        let new_idx = staging.join(format!("p-{name}.idx"));
        let new_tags = staging.join("tags");
        let idx_bytes = fs::read(&new_idx).map_err(Error::io("read", &new_idx))?;
        let tags = self.tags_in(&idx_bytes, rev.as_str().len() / 2)?;
        fs::write(&new_tags, tags).map_err(Error::io("write", &new_tags))?;
        crash_point("git-pack-written");

        let (pack, idx, tag_file) = self.pack_paths(rev);
        let dir = self.path().join(PACKS);
        fs::create_dir_all(&dir).map_err(Error::io("create directory", &dir))?;
        self.remove_rev_pack(rev)?;
        for (from, to) in [(&new_tags, &tag_file), (&new_pack, &pack), (&new_idx, &idx)] {
            sync_read_only(from)?;
            zan_fs::rename(from, to).map_err(Error::io("rename", from))?;
            crash_point("git-pack-renamed");
        }
        zan_fs::sync_dir(&dir)?;
        Ok(RevPack {
            pack,
            idx,
            tags: tag_file,
            name,
        })
    }

    /// The lines of `packed-refs` for the tags of the store whose object is
    /// in the pack with the index `idx`, sorted by name.
    fn tags_in(&self, idx: &[u8], hash_len: usize) -> Result<String, Error> {
        let git = self.store().git();
        let mut cmd = git.local();
        cmd.arg("--git-dir").arg(self.path()).args([
            "for-each-ref",
            "--format=%(objectname) %(refname)",
            "refs/tags",
        ]);
        let out = git.run(cmd, "for-each-ref", None)?.stdout;
        let text = String::from_utf8_lossy(&out);
        let mut lines: Vec<(&str, &str)> = text
            .lines()
            .filter_map(|line| line.split_once(' '))
            .filter(|(id, name)| {
                name.starts_with("refs/tags/")
                    && !name.contains(char::is_control)
                    && decode_hex(id).is_some_and(|id| id.len() == hash_len && idx_has(idx, &id))
            })
            .collect();
        lines.sort_by(|a, b| a.1.cmp(b.1));
        let mut tags = String::new();
        for (id, name) in lines {
            let _ = writeln!(tags, "{id} {name}");
        }
        Ok(tags)
    }

    /// Puts the pack into the `.git` of a new checkout: the pack and the
    /// index with [`zan_fs::link_or_copy`], a `.promisor` file, and the
    /// tags in `packed-refs`. The `.promisor` file tells git that the
    /// remote has the objects that the pack does not have, for example the
    /// files of older commits. Gives the mode of the pack.
    pub(crate) fn place_pack(&self, pack: &RevPack, git_dir: &Path) -> Result<LinkMode, Error> {
        let dir = git_dir.join("objects/pack");
        let base = dir.join(format!("pack-{}", pack.name));
        let first = self.store().link_mode();
        let mode = zan_fs::link_or_copy(first, &pack.pack, &base.with_extension("pack"))?;
        zan_fs::link_or_copy(first, &pack.idx, &base.with_extension("idx"))?;
        let promisor = base.with_extension("promisor");
        fs::write(&promisor, "").map_err(Error::io("write", &promisor))?;
        let tags = fs::read(&pack.tags).map_err(Error::io("read", &pack.tags))?;
        if !tags.is_empty() {
            let refs = git_dir.join("packed-refs");
            fs::write(&refs, tags).map_err(Error::io("write", &refs))?;
        }
        Ok(mode)
    }
}

impl GitStore {
    /// Removes each pack in `git-v1/*/zan-packs/` that no package links,
    /// and the store trees of their revisions. See [`remove_unused_packs`].
    pub fn remove_unused_packs(&self) -> Result<RemovedPacks, Error> {
        unused_packs(&self.open_store()?, self.lock, false)
    }
}

/// Removes each pack in `git-v1/*/zan-packs/` of `store` that no package
/// links. A package with a copy of the pack does not need it either, so
/// the removal never breaks a package. The next checkout of the revision
/// makes the pack again. With `dry_run`, zan only counts the packs and
/// their bytes, and takes no lock. This needs no git program, so
/// `zan gc` can run it on a computer without git.
///
/// On Unix a pack is unused when its link count is 1. Other systems
/// give no link count, and there zan removes all packs. zan takes the
/// lock of each repository, so a checkout that runs at the same time
/// keeps its pack.
///
/// The store tree of a revision in `git-v1/*/zan-trees/` goes with its
/// pack, and so does a tree with no pack or no marker.
pub fn remove_unused_packs(store: &Store, dry_run: bool) -> Result<RemovedPacks, Error> {
    unused_packs(store, LockOptions::exclusive(), dry_run)
}

/// Removes or counts the unused packs and store trees of the repositories
/// of `store`.
fn unused_packs(store: &Store, lock: LockOptions, dry_run: bool) -> Result<RemovedPacks, Error> {
    let mut removed = RemovedPacks::default();
    let bucket = store.root().join(BUCKET);
    let iter = match fs::read_dir(&bucket) {
        Ok(iter) => iter,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(removed),
        Err(e) => return Err(Error::io("read directory", &bucket)(e)),
    };
    for entry in iter.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.len() != 16 || !name.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        let _lock: Option<LockFile> = if dry_run {
            None
        } else {
            Some(lock.lock(&bucket.join(format!("{name}.lock")), |_| {})?)
        };
        let kept = remove_unused_in(&entry.path().join(PACKS), dry_run, &mut removed)?;
        let trees = format!("{BUCKET}/{name}/{TREES}");
        remove_unused_trees(store, &trees, &kept, dry_run, &mut removed)?;
    }
    Ok(removed)
}

/// Removes the unused packs in `dir`, and the files of packs that a crash
/// left incomplete. Gives the revisions of the packs that stay.
fn remove_unused_in(
    dir: &Path,
    dry_run: bool,
    removed: &mut RemovedPacks,
) -> Result<HashSet<String>, Error> {
    let mut kept = HashSet::new();
    let iter = match fs::read_dir(dir) {
        Ok(iter) => iter,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(kept),
        Err(e) => return Err(Error::io("read directory", dir)(e)),
    };
    let mut stems: Vec<String> = iter
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            let (stem, ext) = name.rsplit_once('.')?;
            matches!(ext, "pack" | "idx" | "tags").then(|| stem.to_owned())
        })
        .collect();
    stems.sort();
    stems.dedup();
    for stem in stems {
        let files = ["idx", "pack", "tags"].map(|ext| dir.join(format!("{stem}.{ext}")));
        let metas = files.each_ref().map(|f| fs::symlink_metadata(f).ok());
        let used = metas.iter().flatten().any(|m| links(m) > 1);
        let complete = metas.iter().all(Option::is_some);
        if used && complete {
            kept.insert(stem);
            continue;
        }
        for (file, meta) in files.iter().zip(&metas) {
            if !dry_run {
                zan_store::remove_tree(file).map_err(Error::io("remove", file))?;
            }
            removed.bytes += meta.as_ref().map_or(0, zan_store::disk_bytes);
        }
        if complete {
            removed.packs += 1;
        }
    }
    Ok(kept)
}

/// Removes each store tree in `bucket` (relative to the store root) whose
/// revision is not in `kept`, or that has no marker. The marker goes
/// first, so a checkout never sees a part of a tree as complete.
fn remove_unused_trees(
    store: &Store,
    bucket: &str,
    kept: &HashSet<String>,
    dry_run: bool,
    removed: &mut RemovedPacks,
) -> Result<(), Error> {
    let dir = store.root().join(bucket);
    let iter = match fs::read_dir(&dir) {
        Ok(iter) => iter,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(Error::io("read directory", &dir)(e)),
    };
    // A tree is a directory `<rev>` and the marker `<rev>.ok`, where
    // `<rev>` is a SHA-1 commit id. Each other name stays: a file `.ok`
    // would give the empty name, and the shared directory of that name is
    // the `zan-trees` directory itself.
    let suffix = format!(".{}", zan_store::SHARED_MARKER_EXT);
    let mut names: Vec<String> = iter
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            let rev = name.strip_suffix(&suffix).unwrap_or(&name);
            is_tree_name(rev).then(|| rev.to_owned())
        })
        .collect();
    names.sort();
    names.dedup();
    for name in names {
        let shared = store.shared_dir(bucket, &name);
        if kept.contains(&name) && shared.marker_path().is_file() {
            continue;
        }
        // A revision that zan does not copy has an empty directory.
        let files = shared.path().join("files").is_dir();
        let bytes = zan_store::own_bytes(&[shared.path().to_path_buf()])?;
        if !dry_run {
            shared.remove(store)?;
        }
        if files {
            removed.trees += 1;
            removed.tree_bytes += bytes;
        }
    }
    Ok(())
}

/// Whether `name` can be the name of a store tree: 40 lowercase hex
/// digits, as a SHA-1 commit id.
fn is_tree_name(name: &str) -> bool {
    name.len() == 40 && name.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// What [`verify_packs`] found.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VerifiedPacks {
    /// The number of packs that zan read to the end.
    pub packs: u64,
    /// The packs whose bytes do not match the checksum at their end.
    pub damaged: Vec<DamagedPack>,
    /// The packs that zan could not read, for example because the disk
    /// gave an I/O error.
    pub unreadable: Vec<UnreadablePack>,
}

/// A pack whose bytes changed after git wrote it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DamagedPack {
    /// The revision of the pack.
    pub rev: String,
    /// The `.pack` file. The `.idx` and `.tags` files of the same name
    /// are next to it.
    pub path: PathBuf,
    /// Whether a package also has the file as a hard link. That package
    /// has the same damaged bytes. Only Unix gives a link count.
    pub linked: bool,
    /// The device and the inode of the file on Unix, so that a caller can
    /// find the packages that link it.
    pub file_id: Option<(u64, u64)>,
}

/// A pack that zan could not read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnreadablePack {
    /// The `.pack` file.
    pub path: PathBuf,
    /// What went wrong.
    pub error: String,
}

/// Reads each pack in `git-v1/*/zan-packs/` of `store` and compares the
/// hash of its bytes with the checksum at its end. This changes nothing
/// and takes no lock: zan writes a pack in `tmp/` and renames it into
/// place, and a pack that `zan gc` removed during the check is skipped.
///
/// The check finds bytes that changed after git wrote the pack, for
/// example by a fault of the disk. It does not find a pack that git wrote
/// wrong, because the checksum is then the hash of the wrong bytes. `git
/// index-pack --verify` finds that too, but it needs 1.4 s for the pack of
/// Mathlib, and this check needs about 0.1 s.
pub fn verify_packs(store: &Store) -> Result<VerifiedPacks, Error> {
    let mut found = VerifiedPacks::default();
    let bucket = store.root().join(BUCKET);
    let repos = match fs::read_dir(&bucket) {
        Ok(iter) => iter,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(found),
        Err(e) => return Err(Error::io("read directory", &bucket)(e)),
    };
    let mut repos: Vec<PathBuf> = repos
        .flatten()
        .filter(|e| {
            let name = e.file_name();
            let name = name.to_string_lossy();
            name.len() == 16 && name.bytes().all(|b| b.is_ascii_hexdigit())
        })
        .map(|e| e.path())
        .collect();
    repos.sort();
    for repo in repos {
        verify_packs_in(&repo.join(PACKS), &mut found)?;
    }
    Ok(found)
}

/// Checks the packs in `dir`. See [`verify_packs`].
fn verify_packs_in(dir: &Path, found: &mut VerifiedPacks) -> Result<(), Error> {
    let iter = match fs::read_dir(dir) {
        Ok(iter) => iter,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(Error::io("read directory", dir)(e)),
    };
    let mut revs: Vec<String> = iter
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            let rev = name.strip_suffix(".pack")?;
            let hex = rev.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
            (hex && matches!(rev.len(), 40 | 64)).then(|| rev.to_owned())
        })
        .collect();
    revs.sort();
    for rev in revs {
        let path = dir.join(format!("{rev}.pack"));
        match pack_is_sound(&path, rev.len() == 64) {
            Ok(true) => found.packs += 1,
            Ok(false) => {
                found.packs += 1;
                let meta = fs::symlink_metadata(&path).ok();
                found.damaged.push(DamagedPack {
                    rev,
                    linked: meta.as_ref().is_some_and(|m| links(m) > 1),
                    file_id: meta.as_ref().and_then(file_id),
                    path,
                });
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => found.unreadable.push(UnreadablePack {
                path,
                error: e.to_string(),
            }),
        }
    }
    Ok(())
}

/// The device and the inode of a file. Other systems than Unix give
/// `None`.
#[cfg(unix)]
#[allow(clippy::unnecessary_wraps, reason = "other systems give None")]
fn file_id(meta: &fs::Metadata) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    Some((meta.dev(), meta.ino()))
}

#[cfg(not(unix))]
fn file_id(_meta: &fs::Metadata) -> Option<(u64, u64)> {
    None
}

/// Whether the hash of the bytes of `pack` before its checksum is that
/// checksum. A pack of a SHA-256 repository uses SHA-256, else SHA-1.
fn pack_is_sound(pack: &Path, sha256: bool) -> io::Result<bool> {
    if sha256 {
        pack_sum_matches::<sha2::Sha256>(pack)
    } else {
        pack_sum_matches::<sha1::Sha1>(pack)
    }
}

fn pack_sum_matches<D: sha2::Digest>(pack: &Path) -> io::Result<bool> {
    let hash_len = <D as sha2::Digest>::output_size();
    let mut file = File::open(pack)?;
    let len = file.metadata()?.len();
    let Some(body) = len.checked_sub(hash_len as u64) else {
        return Ok(false);
    };
    let mut hasher = D::new();
    let mut buf = vec![0; 1 << 20];
    let mut left = body;
    while left > 0 {
        let want = usize::try_from(left).map_or(buf.len(), |l| l.min(buf.len()));
        file.read_exact(&mut buf[..want])?;
        hasher.update(&buf[..want]);
        left -= want as u64;
    }
    let mut sum = vec![0; hash_len];
    file.read_exact(&mut sum)?;
    Ok(hasher.finalize()[..] == sum[..])
}

/// The number of hard links. Other systems than Unix give 1.
#[cfg(unix)]
fn links(meta: &fs::Metadata) -> u64 {
    std::os::unix::fs::MetadataExt::nlink(meta)
}

#[cfg(not(unix))]
fn links(_meta: &fs::Metadata) -> u64 {
    1
}

/// Syncs a new file to the disk and makes it read-only, so that no
/// process writes to a pack that projects share through hard links.
pub(crate) fn sync_read_only(path: &Path) -> Result<(), Error> {
    // git makes its packs read-only, and a sync on Windows needs write
    // access. The file is new and only this process uses it.
    let mut perms = fs::metadata(path)
        .map_err(Error::io("read the metadata of", path))?
        .permissions();
    #[allow(
        clippy::permissions_set_readonly_false,
        reason = "the file is new and only this process uses it"
    )]
    perms.set_readonly(false);
    fs::set_permissions(path, perms.clone())
        .map_err(Error::io("change the permissions of", path))?;
    let file = OpenOptions::new()
        .write(true)
        .open(path)
        .map_err(Error::io("open", path))?;
    file.sync_all().map_err(Error::io("sync", path))?;
    #[cfg(unix)]
    {
        perms = std::os::unix::fs::PermissionsExt::from_mode(0o444);
    }
    #[cfg(not(unix))]
    perms.set_readonly(true);
    file.set_permissions(perms)
        .map_err(Error::io("change the permissions of", path))
}

/// The checksum at the end of the pack, in hex, if the pack and the
/// index look complete and belong together. A missing file gives `None`.
///
/// An index of version 2 ends with the checksum of its pack and then its
/// own checksum.
pub(crate) fn pack_name(pack: &Path, idx: &Path, hash_len: usize) -> io::Result<Option<String>> {
    let (Some(pack_end), Some(idx_end)) = (
        read_ends(pack, 4, 12 + hash_len, hash_len)?,
        read_ends(
            idx,
            IDX_HEADER.len(),
            IDX_HEADER.len() + FANOUT + 2 * hash_len,
            2 * hash_len,
        )?,
    ) else {
        return Ok(None);
    };
    let ((pack_head, pack_sum), (idx_head, idx_sums)) = (pack_end, idx_end);
    if pack_head != b"PACK" || idx_head != IDX_HEADER || idx_sums[..hash_len] != pack_sum[..] {
        return Ok(None);
    }
    Ok(Some(encode_hex(&pack_sum)))
}

/// The first `head` and the last `tail` bytes of a file of at least `min`
/// bytes. A missing or shorter file gives `None`.
fn read_ends(
    path: &Path,
    head: usize,
    min: usize,
    tail: usize,
) -> io::Result<Option<(Vec<u8>, Vec<u8>)>> {
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let len = file.metadata()?.len();
    if len < min as u64 {
        return Ok(None);
    }
    let mut start = vec![0; head];
    file.read_exact(&mut start)?;
    let mut end = vec![0; tail];
    file.seek(SeekFrom::End(-i64::try_from(tail).unwrap_or(i64::MAX)))?;
    file.read_exact(&mut end)?;
    Ok(Some((start, end)))
}

/// Whether the index of version 2 `idx` names the object `id`. The names
/// come after the fan-out table, sorted.
fn idx_has(idx: &[u8], id: &[u8]) -> bool {
    let Some(&first) = id.first() else {
        return false;
    };
    let count = |i: usize| -> Option<usize> {
        let at = IDX_HEADER.len() + i * 4;
        let bytes: [u8; 4] = idx.get(at..at + 4)?.try_into().ok()?;
        usize::try_from(u32::from_be_bytes(bytes)).ok()
    };
    let lo = if first == 0 {
        Some(0)
    } else {
        count(usize::from(first) - 1)
    };
    let (Some(lo), Some(hi)) = (lo, count(usize::from(first))) else {
        return false;
    };
    let names = IDX_HEADER.len() + FANOUT;
    let Some(slice) = idx.get(names + lo * id.len()..names + hi * id.len()) else {
        return false;
    };
    let ids: Vec<&[u8]> = slice.chunks_exact(id.len()).collect();
    ids.binary_search(&id).is_ok()
}

fn decode_hex(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) {
        return None;
    }
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(text.get(i..i + 2)?, 16).ok())
        .collect()
}

fn encode_hex(bytes: &[u8]) -> String {
    let mut text = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(text, "{b:02x}");
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An index of version 2 with the sorted names `ids` and no offsets.
    fn index(ids: &[[u8; 20]]) -> Vec<u8> {
        let mut out = IDX_HEADER.to_vec();
        for b in 0..=255_u8 {
            let n = ids.iter().filter(|id| id[0] <= b).count();
            out.extend(u32::try_from(n).unwrap().to_be_bytes());
        }
        for id in ids {
            out.extend(id);
        }
        out
    }

    #[test]
    fn finds_names_in_an_index() {
        let mut ids = [[0_u8; 20], [0x10; 20], [0x10; 20], [0xff; 20]];
        ids[2][19] = 0x11;
        let idx = index(&ids);
        for id in &ids {
            assert!(idx_has(&idx, id));
        }
        let mut other = [0x10_u8; 20];
        other[19] = 0x05;
        assert!(!idx_has(&idx, &other));
        assert!(!idx_has(&idx, &[0x80; 20]));
        assert!(!idx_has(&idx[..100], &[0xff; 20]));
        assert!(!idx_has(&idx, &[]));
    }

    #[test]
    fn hex_goes_both_ways() {
        let bytes = decode_hex("00ff10Ab").unwrap();
        assert_eq!(bytes, [0, 0xff, 0x10, 0xab]);
        assert_eq!(encode_hex(&bytes), "00ff10ab");
        assert_eq!(decode_hex("abc"), None);
        assert_eq!(decode_hex("zz"), None);
    }

    #[test]
    fn a_pack_and_an_index_must_match() {
        let dir = tempfile::tempdir().unwrap();
        let (pack, idx) = (dir.path().join("p.pack"), dir.path().join("p.idx"));
        let sum = [7_u8; 20];
        let mut pack_bytes = b"PACK\0\0\0\x02\0\0\0\0".to_vec();
        pack_bytes.extend(sum);
        let mut idx_bytes = index(&[]);
        idx_bytes.extend(sum);
        idx_bytes.extend([9_u8; 20]);
        assert_eq!(pack_name(&pack, &idx, 20).unwrap(), None);
        fs::write(&pack, &pack_bytes).unwrap();
        assert_eq!(pack_name(&pack, &idx, 20).unwrap(), None);
        fs::write(&idx, &idx_bytes).unwrap();
        assert_eq!(pack_name(&pack, &idx, 20).unwrap(), Some("07".repeat(20)));
        // A pack from another run.
        pack_bytes.pop();
        pack_bytes.push(8);
        fs::write(&pack, &pack_bytes).unwrap();
        assert_eq!(pack_name(&pack, &idx, 20).unwrap(), None);
        // A short pack.
        fs::write(&pack, b"PACK").unwrap();
        assert_eq!(pack_name(&pack, &idx, 20).unwrap(), None);
    }
}
