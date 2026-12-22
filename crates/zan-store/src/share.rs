//! Shared data: the hard links and the clones of a file.
//!
//! A size count must count shared data one time. Hard links share an
//! inode. On macOS a file that dyld loads is a clone of its object (see
//! [`zan_fs::loaded_by_dyld`]). A clone is a separate inode, so zan counts
//! a clone group by its clone id. zan asks for the clone group only for the
//! files that can be clones, so that a count of a large store stays fast.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;

/// The key under which zan counts the data of a file one time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(not(unix), allow(dead_code, reason = "only Unix has shared data"))]
pub(crate) enum DataKey {
    /// An inode with more than one hard link: the device and the inode
    /// number.
    Inode(u64, u64),
    /// A clone group: the device and the clone id.
    Clones(u64, u64),
}

/// How a file shares its data with other names.
#[derive(Debug, Clone, Copy)]
#[cfg_attr(not(unix), allow(dead_code, reason = "only Unix has shared data"))]
pub(crate) struct Sharing {
    /// The key of the shared data.
    pub(crate) key: DataKey,
    /// The device of the file.
    pub(crate) dev: u64,
    /// The inode number of the file.
    pub(crate) ino: u64,
    /// The names of the data: the hard links of an inode, or the inodes of
    /// a clone group.
    pub(crate) names: u64,
}

/// How the file at `path` shares its data, or `None` if it has one name
/// and no clones. `object` tells that the file is in `objects-v1`.
#[cfg(unix)]
pub(crate) fn sharing(path: &Path, meta: &fs::Metadata, object: bool) -> Option<Sharing> {
    use std::os::unix::fs::MetadataExt;
    if meta.is_dir() {
        return None;
    }
    let (dev, ino) = (meta.dev(), meta.ino());
    if may_be_clone(path, meta, object)
        && let Some(group) = zan_fs::clone_group(path)
    {
        return Some(Sharing {
            key: DataKey::Clones(dev, group.id),
            dev,
            ino,
            names: group.files,
        });
    }
    (meta.nlink() > 1).then_some(Sharing {
        key: DataKey::Inode(dev, ino),
        dev,
        ino,
        names: meta.nlink(),
    })
}

/// How the file at `path` shares its data. Other systems than Unix have no
/// link count in std, so each path counts.
#[cfg(not(unix))]
pub(crate) fn sharing(_path: &Path, _meta: &fs::Metadata, _object: bool) -> Option<Sharing> {
    None
}

/// Whether the file can be a clone: on macOS, a file that dyld loads, or
/// an object with one link. The name of an object does not show that dyld
/// loads it, because a library has no execute bit. All other objects of a
/// toolchain have a hard link.
#[cfg(unix)]
fn may_be_clone(path: &Path, meta: &fs::Metadata, object: bool) -> bool {
    use std::os::unix::fs::MetadataExt;
    if !cfg!(target_os = "macos") || !meta.is_file() {
        return false;
    }
    if object && meta.nlink() == 1 {
        return true;
    }
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    zan_fs::loaded_by_dyld(name, meta.mode() & 0o111 != 0)
}

/// The shared data that a count has seen, with a value of type `T` for
/// each key.
#[derive(Debug)]
pub(crate) struct Groups<T> {
    groups: HashMap<DataKey, Group<T>>,
    /// The clone group of each inode that is in one, so that a hard link of
    /// a clone counts with its group.
    alias: HashMap<(u64, u64), DataKey>,
}

impl<T> Default for Groups<T> {
    fn default() -> Self {
        Self {
            groups: HashMap::new(),
            alias: HashMap::new(),
        }
    }
}

/// The names of one piece of shared data that a count has seen.
#[derive(Debug)]
pub(crate) struct Group<T> {
    /// The names that the count has seen: paths of an inode, or inodes of
    /// a clone group.
    pub(crate) here: u64,
    /// All names, see [`Sharing::names`].
    pub(crate) names: u64,
    /// The inodes of a clone group that the count has seen.
    inodes: HashSet<u64>,
    /// The value of the caller.
    pub(crate) value: T,
}

impl<T> Groups<T> {
    /// The key of `sharing`, with a hard link of a clone in its group.
    fn key(&self, sharing: &Sharing) -> DataKey {
        match sharing.key {
            DataKey::Inode(dev, ino) => self.alias.get(&(dev, ino)).copied().unwrap_or(sharing.key),
            key @ DataKey::Clones(..) => key,
        }
    }

    /// Record a name. The result is `true` if the count sees the data for
    /// the first time, and the group. `value` makes the value of a new
    /// group.
    pub(crate) fn add(
        &mut self,
        sharing: &Sharing,
        value: impl FnOnce() -> T,
    ) -> (bool, &mut Group<T>) {
        if let DataKey::Clones(..) = sharing.key {
            self.alias.insert((sharing.dev, sharing.ino), sharing.key);
        }
        let key = self.key(sharing);
        let mut first = false;
        let group = self.groups.entry(key).or_insert_with(|| {
            first = true;
            Group {
                here: 0,
                names: sharing.names,
                inodes: HashSet::new(),
                value: value(),
            }
        });
        match key {
            DataKey::Inode(..) => group.here += 1,
            DataKey::Clones(..) => {
                if group.inodes.insert(sharing.ino) {
                    group.here += 1;
                }
            }
        }
        (first, group)
    }

    /// The group of `sharing`, if the count has seen it.
    pub(crate) fn get(&self, sharing: &Sharing) -> Option<&Group<T>> {
        self.groups.get(&self.key(sharing))
    }

    /// All groups.
    pub(crate) fn values(&self) -> impl Iterator<Item = &Group<T>> {
        self.groups.values()
    }

    /// All groups, by value.
    pub(crate) fn into_values(self) -> impl Iterator<Item = Group<T>> {
        self.groups.into_values()
    }
}
