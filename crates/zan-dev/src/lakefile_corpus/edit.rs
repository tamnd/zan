//! `zan-dev lakefile-corpus DIR --edit OUT`: edit each `lakefile.toml` of
//! a corpus as `zan add`, `zan remove` and `zan upgrade` do (spec 08.2.6).
//!
//! For each file, the command adds a package from Reservoir, from git and
//! from a directory. Each add must give an entry that Lake reads with the
//! wanted values (the edit checks this itself), a second add of the same
//! package must change nothing, and a remove after the add must give the
//! bytes of the original file. If the file has a `[[require]]`, the
//! command also removes the first one and changes its `rev`.
//!
//! Each edited file goes to `OUT/EDIT/PATH`, so that real Lake can read it
//! with `lake translate-config toml`. Then
//! `zan-dev lakefile-corpus OUT/EDIT --lake 37 --expect DIR` compares what
//! zan and Lake read.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use zan_lakefile::{Change, EditError, Edited, Lakefile, NewRequire, NewSource, Pin, Source};

use super::{LAKEFILE, Options, Result, lake_for};

/// The name of the package that the command adds.
const PROBE: &str = "zan_probe";

fn probes() -> [(&'static str, NewRequire); 3] {
    let new = |source| NewRequire {
        name: PROBE.to_owned(),
        source,
    };
    [
        (
            "add-reservoir",
            new(NewSource::Reservoir {
                scope: "leanprover-community".to_owned(),
                pin: Pin::Rev("v4.37.0".to_owned()),
            }),
        ),
        (
            "add-git",
            new(NewSource::Git {
                url: "https://github.com/leanprover-community/batteries".to_owned(),
                rev: Some("main".to_owned()),
                sub_dir: None,
            }),
        ),
        (
            "add-path",
            new(NewSource::Path {
                dir: "../zan_probe".to_owned(),
                copy: false,
            }),
        ),
    ]
}

/// The counts of the results of each edit.
#[derive(Debug, Default)]
struct Tally(BTreeMap<String, usize>);

impl Tally {
    fn count(&mut self, edit: &str, result: &str) {
        *self.0.entry(format!("{edit}: {result}")).or_default() += 1;
    }

    /// Count an error. Errors other than a Lake release that cannot read
    /// the entry are printed with the file.
    fn error(&mut self, rel: &str, edit: &str, e: &EditError) {
        let kind = match e {
            EditError::NotFound { .. } => "not found",
            EditError::Duplicate { .. } => "two entries with the name",
            EditError::Unsupported { .. } => "the Lake release cannot read it",
            EditError::Layout { .. } => "a layout that zan does not edit",
            EditError::Check { .. } => "the check after the edit failed",
        };
        if !matches!(e, EditError::Unsupported { .. }) {
            println!("{rel}: {edit}: {e}");
        }
        self.count(edit, kind);
    }

    /// Count a problem that the edit methods must not have.
    fn problem(&mut self, rel: &str, edit: &str, what: &str) {
        println!("{rel}: {edit}: {what}");
        self.count(edit, &format!("PROBLEM: {what}"));
    }
}

pub(super) fn run(options: &Options, out: &Path, files: &[String]) -> Result<()> {
    let mut tally = Tally::default();
    let mut read = 0;
    for rel in files {
        let text = fs::read_to_string(options.dir.join(rel))?;
        let Some(lake) = lake_for(options, rel) else {
            continue;
        };
        let Ok(file) = Lakefile::parse(LAKEFILE, &text, lake) else {
            continue;
        };
        read += 1;
        for (edit, new) in probes() {
            match file.add_require(&new) {
                Ok(edited) => {
                    check_add(&mut tally, rel, edit, &text, &new, &edited);
                    write(out, edit, rel, &edited)?;
                }
                Err(e) => tally.error(rel, edit, &e),
            }
        }
        let Some(first) = file.config().requires.first() else {
            continue;
        };
        let name = first.name.plain();
        match file.remove_require(&name) {
            Ok(edited) => {
                tally.count("remove", "ok");
                write(out, "remove", rel, &edited)?;
            }
            Err(e) => tally.error(rel, "remove", &e),
        }
        if matches!(first.source, Some(Source::Path { .. })) {
            continue;
        }
        match file.set_require_rev(&name, "v0.0.0-zan") {
            Ok(edited) => {
                tally.count("set-rev", "ok");
                write(out, "set-rev", rel, &edited)?;
            }
            Err(e) => tally.error(rel, "set-rev", &e),
        }
    }
    println!("{} files, {read} read", files.len());
    for (what, n) in &tally.0 {
        println!("  {n:5}  {what}");
    }
    Ok(())
}

/// Check an add: a second add changes nothing, and a remove gives the
/// original bytes.
fn check_add(
    tally: &mut Tally,
    rel: &str,
    edit: &str,
    text: &str,
    new: &NewRequire,
    edited: &Edited,
) {
    if edited.change != Change::Added {
        tally.problem(rel, edit, "the package was there");
        return;
    }
    match edited.file.add_require(new) {
        Ok(again) if again.change == Change::Unchanged => {}
        Ok(_) => tally.problem(rel, edit, "a second add changed the file"),
        Err(e) => tally.problem(rel, edit, &format!("a second add failed: {e}")),
    }
    match edited.file.remove_require(PROBE) {
        Ok(back) if back.file.to_string() == text => tally.count(edit, "ok"),
        Ok(_) => tally.problem(rel, edit, "add then remove gives other bytes"),
        Err(e) => tally.problem(rel, edit, &format!("the remove after the add failed: {e}")),
    }
}

fn write(out: &Path, edit: &str, rel: &str, edited: &Edited) -> Result<()> {
    let path = out.join(edit).join(rel);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, edited.file.to_string())?;
    Ok(())
}
