//! Which `require` or which manifest gives each package its entry, in the
//! order of `lake update`.
//!
//! [`crate::resolve`] locks the entry of a package the first time that it
//! meets the package: either at a `require`, or in the manifest of a
//! dependency (`addDependencyEntries`). A later `require` or manifest with
//! the same name does not count. [`origins`] walks the packages in the
//! same order as `Resolver::run` and `Resolver::resolve_deps`, with no
//! source and no checkout. `zan why` uses it to say which manifest set a
//! pin. The tests in `tests/origin.rs` compare it with [`crate::resolve`].

use std::collections::BTreeMap;

use zan_imports::Name;

/// What [`origins`] knows of a package.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Known {
    /// The names of the `require`s, in the order of the lakefile.
    pub requires: Vec<Name>,
    /// The names of the entries of its manifest. Empty if it has no
    /// manifest.
    pub pins: Vec<Name>,
}

/// Where the entry of a package comes from in a full `lake update`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Origin {
    /// A `require` of this package. The root package is one too.
    Require(Name),
    /// The manifest of this package.
    Manifest(Name),
}

/// The origin of each package that a full `lake update` meets, from the
/// `require`s of the root and from `known`. `root_first` is the order of
/// Lake from Lean v4.37, and of older Lake when it updates the toolchain
/// (see `UpdateEpoch::root_first`).
///
/// `known` gives `None` for a package whose `require`s or manifest are not
/// known, such as a package that is not on the disk. Each package that the
/// walk meets after it has `None` as its origin, because the unknown
/// package could have set it.
pub fn origins(
    root: &Name,
    root_requires: &[Name],
    root_first: bool,
    known: &mut dyn FnMut(&Name) -> Option<Known>,
) -> BTreeMap<Name, Option<Origin>> {
    let mut walk = Walk {
        locked: BTreeMap::new(),
        packages: vec![(root.clone(), root_requires.to_vec())],
        blind: false,
        known,
    };
    if root_first {
        let mut deps = Vec::with_capacity(root_requires.len());
        for name in root_requires.iter().rev() {
            walk.lock(name, Origin::Require(root.clone()));
            deps.push(name.clone());
        }
        let start = walk.packages.len();
        for name in &deps {
            walk.add(name);
        }
        if start != walk.packages.len() {
            walk.resolve_deps(start);
        }
    } else {
        walk.resolve_deps(0);
    }
    walk.locked
}

struct Walk<'k> {
    locked: BTreeMap<Name, Option<Origin>>,
    /// The packages that the walk added, with their `require`s. The root is
    /// first.
    packages: Vec<(Name, Vec<Name>)>,
    /// True after a package that is not known.
    blind: bool,
    known: &'k mut dyn FnMut(&Name) -> Option<Known>,
}

impl Walk<'_> {
    /// Lock `name` if it is not locked.
    fn lock(&mut self, name: &Name, origin: Origin) {
        if !self.locked.contains_key(name) {
            let origin = (!self.blind).then_some(origin);
            self.locked.insert(name.clone(), origin);
        }
    }

    /// `addDependencyEntries` and `addDepPackage'`.
    fn add(&mut self, name: &Name) {
        let requires = if let Some(known) = (self.known)(name) {
            for pin in &known.pins {
                self.lock(pin, Origin::Manifest(name.clone()));
            }
            known.requires
        } else {
            self.blind = true;
            Vec::new()
        };
        self.packages.push((name.clone(), requires));
    }

    /// `Workspace.resolveDepsCore`.
    fn resolve_deps(&mut self, start: usize) {
        let mut i = start;
        while i < self.packages.len() {
            let (parent, requires) = self.packages[i].clone();
            for name in requires.iter().rev() {
                if self.packages.iter().any(|(p, _)| p == name) {
                    continue;
                }
                self.lock(name, Origin::Require(parent.clone()));
                self.add(name);
            }
            i += 1;
        }
    }
}
