//! The files of `zan add` and `zan remove`: the lakefile of a
//! `lakefile.lean` workspace, and the changes to the manifest.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::Path;

use zan_manifest::{Manifest, Source};

use super::Error;

/// The bytes of a file of the workspace, or `None` if it does not exist.
pub(crate) fn read(ws: &Path, rel: &str) -> Result<Option<Vec<u8>>, Error> {
    let path = ws.join(rel);
    match fs::read(&path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(source) => Err(Error::Io {
            op: "read",
            path,
            source,
        }),
    }
}

/// How many packages a new manifest adds, removes and changes, as
/// `1 package added, 2 removed`.
pub(crate) fn manifest_change(old: Option<&Manifest>, new: &Manifest) -> String {
    let sources = |m: &Manifest| -> BTreeMap<String, Source> {
        m.packages
            .iter()
            .map(|e| (e.name.to_string(), e.source.clone()))
            .collect()
    };
    let old = old.map_or_else(BTreeMap::new, sources);
    let new = sources(new);
    let added = new.keys().filter(|n| !old.contains_key(*n)).count();
    let removed = old.keys().filter(|n| !new.contains_key(*n)).count();
    let changed = new
        .iter()
        .filter(|(n, s)| old.get(*n).is_some_and(|o| o != *s))
        .count();
    let counts = [(added, "added"), (removed, "removed"), (changed, "changed")];
    let mut parts = Vec::new();
    for (n, what) in counts.into_iter().filter(|(n, _)| *n > 0) {
        if parts.is_empty() {
            let noun = if n == 1 { "package" } else { "packages" };
            parts.push(format!("{n} {noun} {what}"));
        } else {
            parts.push(format!("{n} {what}"));
        }
    }
    if parts.is_empty() {
        return "no package changed".to_owned();
    }
    parts.join(", ")
}

/// A clone of a Git package that the new manifest does not have.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Gone {
    /// The directory, relative to the workspace.
    pub(crate) dir: String,
    /// The URL in the old manifest.
    pub(crate) url: String,
    /// The revision in the old manifest.
    pub(crate) commit: String,
    /// The root needed the package itself, so the user wrote the URL.
    pub(crate) direct: bool,
}

/// The Git packages of `old` that `new` does not have. A path package is
/// never in the list: zan does not touch its directory. A directory that
/// a package of `new` also uses is not in the list. The names are
/// compared without case, because macOS and Windows do so: `Foo` and
/// `foo` are one directory there.
pub(crate) fn gone_clones(old: &Manifest, new: &Manifest, packages_dir: &str) -> Vec<Gone> {
    let dir_of = |e| zan_resolver::entry_dir(e, packages_dir, false).ok();
    let used: Vec<String> = new
        .packages
        .iter()
        .filter_map(dir_of)
        .map(|dir| dir.to_lowercase())
        .collect();
    old.packages
        .iter()
        .filter(|e| !new.packages.iter().any(|n| n.name == e.name))
        .filter_map(|e| match &e.source {
            Source::Git { url, rev, .. } => {
                let dir = dir_of(e)?;
                (!used.contains(&dir.to_lowercase())).then(|| Gone {
                    dir,
                    url: url.clone(),
                    commit: rev.clone(),
                    direct: !e.inherited,
                })
            }
            Source::Path { .. } => None,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn manifest(entries: &[(&str, &str)]) -> Manifest {
        let packages: Vec<String> = entries
            .iter()
            .map(|(name, rev)| {
                format!(
                    r#"{{"url": "https://example.com/{name}", "type": "git", "subDir": null, "scope": "", "rev": "{rev}", "name": "{name}", "manifestFile": "lake-manifest.json", "inputRev": "main", "inherited": false, "configFile": "lakefile.toml"}}"#
                )
            })
            .collect();
        let text = format!(
            r#"{{"version": "1.1.0", "packagesDir": ".lake/packages", "packages": [{}], "name": "app", "lakeDir": ".lake"}}"#,
            packages.join(", ")
        );
        zan_manifest::parse_str(&text).unwrap()
    }

    fn gone_one(name: &str, rev: &str) -> Gone {
        Gone {
            dir: format!(".lake/packages/{name}"),
            url: format!("https://example.com/{name}"),
            commit: rev.to_owned(),
            direct: true,
        }
    }

    #[test]
    fn the_change_counts_packages() {
        let a = manifest(&[("a", "1"), ("b", "1")]);
        let b = manifest(&[("a", "2"), ("c", "1"), ("d", "1")]);
        assert_eq!(
            manifest_change(Some(&a), &b),
            "2 packages added, 1 removed, 1 changed"
        );
        assert_eq!(
            manifest_change(None, &manifest(&[("a", "1")])),
            "1 package added"
        );
        assert_eq!(manifest_change(Some(&a), &a), "no package changed");
        let gone = gone_clones(&a, &b, ".lake/packages");
        assert_eq!(gone, vec![gone_one("b", "1")]);
    }

    #[test]
    fn a_new_name_in_other_case_keeps_the_clone() {
        // On macOS and Windows, `Foo` and `foo` are one directory, so the
        // clone of `Foo` is the clone of `foo` now.
        let old = manifest(&[("Foo", "1"), ("bar", "1")]);
        let new = manifest(&[("foo", "2")]);
        let gone = gone_clones(&old, &new, ".lake/packages");
        assert_eq!(gone, vec![gone_one("bar", "1")]);
    }
}
