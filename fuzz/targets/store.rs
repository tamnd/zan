#![no_main]
//! The store next to a simple model of it. The input is a list of steps, and
//! after each step the store must have exactly what the model has.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, Permissions};
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::time::{Duration, SystemTime};

use libfuzzer_sys::fuzz_target;
use zan_fs::{LinkMode, Linker};
use zan_store::{Entry, Error, ObjectId, PruneOptions, Store, Tree, TreeId};

/// How many different contents there are.
const CONTENTS: usize = 6;
/// How many different trees a test can have, so that a byte can choose some.
const TREES: usize = 8;
const DAMAGED: &[u8] = b"not what the name says";

fuzz_target!(|data: &[u8]| {
    let dir = tempfile::tempdir().expect("a directory for the test");
    let store = Store::open(dir.path().join("store")).expect("a store");
    let mut test = Test {
        store: store.sync(false),
        dir: dir.path().join("places"),
        objects: BTreeMap::new(),
        copies: 0,
        damaged: BTreeSet::new(),
        trees: Vec::new(),
        places: Vec::new(),
        made: 0,
    };
    let (steps, _) = data.as_chunks::<3>();
    for &[step, a, b] in steps.iter().take(64) {
        match step % 8 {
            0 => test.put(a, b),
            1 => test.put_wrong(a, b),
            2 | 3 => test.put_tree(a, b),
            4 => test.checkout(a, b),
            5 => test.release(a),
            6 => test.prune(a, b & 1 == 1),
            _ => test.damage(a),
        }
        test.compare();
    }
});

/// An object: the number of its content, and whether it is a program.
type Key = (usize, bool);

struct Test {
    store: Store,
    /// The directory for the places.
    dir: PathBuf,
    /// The objects in the store. A new file for the same object is another
    /// copy, with its own number.
    objects: BTreeMap<Key, usize>,
    /// The number of copies up to now.
    copies: usize,
    /// The copies that another program changed.
    damaged: BTreeSet<usize>,
    trees: Vec<Known>,
    places: Vec<Place>,
    made: usize,
}

/// A tree that the test made.
struct Known {
    id: TreeId,
    tree: Tree,
    files: Vec<(String, Key)>,
    in_store: bool,
}

/// A directory with the files of a tree. Each file is a link to an object.
struct Place {
    path: PathBuf,
    files: Vec<(String, Key, usize)>,
}

impl Test {
    /// Add an object. The store must write it only if it has no good copy.
    fn put(&mut self, a: u8, b: u8) {
        let key = key(a, b);
        let bytes = content(key.0);
        let id = ObjectId::of(&bytes);
        let object = if b & 2 == 0 {
            self.store.put_bytes(&bytes, key.1)
        } else {
            // In two parts, as from the network.
            let (start, end) = bytes.split_at(bytes.len() / 3);
            let expect = (b & 4 == 0).then_some(id);
            self.store.put_reader(start.chain(end), key.1, expect)
        };
        let object = object.expect("a new object");
        assert_eq!(object.id, id);
        assert_eq!(object.size, bytes.len() as u64);
        let good = |copy| !self.damaged.contains(copy);
        assert_eq!(object.added, !self.objects.get(&key).is_some_and(good));
        if object.added {
            self.copies += 1;
            self.objects.insert(key, self.copies);
        }
    }

    /// Data with another hash than the caller expects changes nothing.
    fn put_wrong(&mut self, a: u8, b: u8) {
        let bytes = content(key(a, b).0);
        let wrong = ObjectId::of(DAMAGED);
        let result = self.store.put_reader(&*bytes, b & 1 == 1, Some(wrong));
        assert!(matches!(result, Err(Error::Mismatch { .. })), "{result:?}");
    }

    /// A tree with some of the contents. Its objects can be missing.
    fn put_tree(&mut self, contents: u8, programs: u8) {
        let bit = |bits: u8, i: usize| bits >> i & 1 == 1;
        let mut files = Vec::new();
        for i in (0..CONTENTS).filter(|&i| bit(contents, i)) {
            files.push((format!("d/{i}"), (i, bit(programs, i))));
        }
        // The first file a second time, with another name.
        if let Some(&(_, first)) = files.first().filter(|_| bit(contents, 7)) {
            files.push(("again".to_owned(), first));
        }
        let mut entries = vec![Entry::dir("d")];
        for (path, key) in &files {
            entries.push(Entry::file(path, ObjectId::of(&content(key.0)), key.1));
        }
        let tree = Tree::new(entries).expect("a tree");
        let known = self.trees.iter().position(|known| known.tree == tree);
        if known.is_none() && self.trees.len() == TREES {
            return;
        }
        let id = self.store.put_tree(&tree).expect("a tree in the store");
        assert_eq!(id, tree.id());
        match known {
            Some(i) => self.trees[i].in_store = true,
            None => self.trees.push(Known {
                id,
                tree,
                files,
                in_store: true,
            }),
        }
    }

    /// Make the files of a tree appear in a new place, or in one that is
    /// there already, which is an error.
    fn checkout(&mut self, a: u8, b: u8) {
        let Some(known) = choose(&self.trees, a) else {
            return;
        };
        let taken = self.places.last().filter(|_| b & 7 == 7);
        let path = match taken {
            Some(place) => place.path.clone(),
            None => self.dir.join(self.made.to_string()),
        };
        let linker = Linker::new(LinkMode::Hardlink);
        let result = self.store.checkout(&known.tree, &path, &linker);
        if taken.is_some() {
            assert!(matches!(result, Err(Error::Exists(_))), "{result:?}");
            return;
        }
        let file = |(path, key): &(String, Key)| {
            let copy = self.objects.get(key)?;
            Some((path.clone(), *key, *copy))
        };
        if let Some(files) = known.files.iter().map(file).collect::<Option<Vec<_>>>() {
            let done = result.expect("each object is there");
            assert_eq!(done.files, files.len() as u64);
            self.places.push(Place { path, files });
            self.made += 1;
        } else {
            let missing = matches!(result, Err(Error::MissingObject { .. }));
            assert!(missing, "{result:?}");
            assert!(!path.exists());
        }
    }

    /// Remove a place.
    fn release(&mut self, a: u8) {
        if self.places.is_empty() {
            let freed = self.store.release(&self.dir.join("none"));
            assert_eq!(freed.expect("nothing to do"), None);
            return;
        }
        let place = self.places.remove(usize::from(a) % self.places.len());
        let freed = self.store.release(&place.path).expect("a release");
        assert!(freed.is_some());
        assert!(!place.path.exists());
    }

    /// Remove all that no root and no place uses. Everything is old.
    fn prune(&mut self, roots: u8, dry_run: bool) {
        let is_root = |i: usize| roots >> i & 1 == 1;
        let ids = self.trees.iter().enumerate();
        let ids = ids.filter(|&(i, _)| is_root(i)).map(|(_, known)| known.id);
        let mut options = PruneOptions::new(ids.collect());
        options.now = SystemTime::now() + Duration::from_secs(3 * 24 * 60 * 60);
        options.dry_run = dry_run;
        let lock = self.store.lock(|_| {}).expect("the lock");
        let pruned = self.store.prune(&lock, &options).expect("a prune");

        let mut used = BTreeSet::new();
        let mut trees = 0;
        for (i, known) in self.trees.iter_mut().enumerate() {
            if known.in_store && is_root(i) {
                used.extend(known.files.iter().map(|&(_, key)| key));
            } else if known.in_store {
                trees += 1;
                known.in_store = dry_run;
            }
        }
        let files = self.places.iter().flat_map(|place| &place.files);
        let linked: BTreeSet<usize> = files.map(|&(_, _, copy)| copy).collect();
        let mut removed = BTreeSet::new();
        let mut kept_by_link = 0;
        for (&key, copy) in &self.objects {
            if used.contains(&key) {
                continue;
            }
            if linked.contains(copy) {
                kept_by_link += 1;
            } else {
                removed.insert(key);
            }
        }
        assert_eq!(pruned.trees, trees);
        assert_eq!(pruned.linked, kept_by_link);
        assert_eq!(pruned.young, 0);
        assert_eq!(pruned.objects, removed.len() as u64);
        assert_eq!(pruned.removed.len(), removed.len());
        for key in &removed {
            let id = ObjectId::of(&content(key.0));
            assert!(pruned.removed.contains_key(&(id, key.1)), "{key:?}");
        }
        if !dry_run {
            self.objects.retain(|key, _| !removed.contains(key));
            let left = fs::read_dir(self.store.tmp()).expect("tmp").count();
            assert_eq!(left, 0, "files in tmp after a prune");
        }
    }

    /// Another program changes an object, also in each place that has it.
    fn damage(&mut self, a: u8) {
        let objects: Vec<(Key, usize)> = self.objects.iter().map(|(&k, &c)| (k, c)).collect();
        let Some(&((number, exec), copy)) = choose(&objects, a) else {
            return;
        };
        let id = ObjectId::of(&content(number));
        let path = self.store.object_path(&id, exec);
        fs::set_permissions(&path, Permissions::from_mode(0o644)).expect("new permissions");
        fs::write(&path, DAMAGED).expect("other data");
        self.damaged.insert(copy);
    }

    /// The store and the places have what the model has.
    fn compare(&self) {
        for number in 0..CONTENTS {
            let id = ObjectId::of(&content(number));
            for exec in [false, true] {
                let copy = self.objects.get(&(number, exec));
                assert_eq!(self.store.has_object(&id, exec), copy.is_some());
                if let Some(copy) = copy {
                    let good = self.store.verify_object(&id, exec).is_ok();
                    assert_eq!(good, !self.damaged.contains(copy));
                }
            }
        }
        for known in &self.trees {
            assert_eq!(self.store.has_tree(&known.id), known.in_store);
            if known.in_store {
                assert_eq!(self.store.tree(&known.id).expect("a tree"), known.tree);
            }
        }
        for place in &self.places {
            for (path, key, copy) in &place.files {
                let data = fs::read(place.path.join(path)).expect("a file");
                if self.damaged.contains(copy) {
                    assert_eq!(data, DAMAGED);
                } else {
                    assert_eq!(data, content(key.0));
                }
            }
        }
        if let Ok(places) = fs::read_dir(&self.dir) {
            assert_eq!(places.count(), self.places.len());
        }
    }
}

fn key(a: u8, b: u8) -> Key {
    (usize::from(a) % CONTENTS, b & 1 == 1)
}

/// From an empty file up to some kilobytes.
fn content(number: usize) -> Vec<u8> {
    vec![b'a'; number * number * 200]
}

fn choose<T>(list: &[T], n: u8) -> Option<&T> {
    list.get(usize::from(n) % list.len().max(1))
}
