//! `zan-dev lakefile-corpus DIR --lean`: run the guarded `lakefile.lean`
//! editor on each `lakefile.lean` of a corpus with a test revision (spec
//! 08.5.5, 08.5.7).
//!
//! For each `require` that has a name, the command changes the revision
//! from the one in the file to a new one with a `"` and a `\` in it. When
//! the editor changes the file, the command checks that it changed only
//! one line, that zan reads the same requires from the new file with only
//! that revision changed, and that the change back gives the original
//! bytes. When the editor refuses, the command counts the reason. A
//! revision that is a plain string in a form that the editor knows must
//! not be refused. The command also adds the `require` line of
//! `zan add` at the end of each file and checks that zan reads it back.
//!
//! The command does not run Lean or Lake on the files, because that would
//! run their code. The check with the probe is for files that the user
//! trusts.

use std::collections::BTreeMap;
use std::fs;

use zan_lakefile::{
    LakeVersion, LeanRefusal, LeanRequire, NewRequire, NewSource, Pin, lean_require_line,
    lean_requires, set_lean_require_rev,
};

use super::{Options, lake_for};

/// The file name for the messages of the editor.
const FILE: &str = "lakefile.lean";

/// The counts of the results.
#[derive(Debug, Default)]
struct Tally(BTreeMap<String, usize>);

impl Tally {
    fn count(&mut self, what: &str, result: &str) {
        *self.0.entry(format!("{what}: {result}")).or_default() += 1;
    }

    /// Count a problem that the editor must not have.
    fn problem(&mut self, rel: &str, what: &str, detail: &str) {
        println!("{rel}: {what}: {detail}");
        self.count(what, "PROBLEM");
    }
}

pub(super) fn run(options: &Options, files: &[String]) {
    let mut tally = Tally::default();
    for rel in files {
        let Ok(text) = fs::read_to_string(options.dir.join(rel)) else {
            tally.count("file", "not UTF-8");
            continue;
        };
        let Some(found) = lean_requires(&text) else {
            match set_lean_require_rev(FILE, &text, "a", "b", "c") {
                Err(e) if matches!(e.reason, LeanRefusal::Unreadable { .. }) => {
                    tally.count("file", "unreadable");
                }
                _ => tally.problem(rel, "file", "unreadable, but the editor did not refuse"),
            }
            continue;
        };
        tally.count("file", "read");
        for (i, require) in found.iter().enumerate() {
            set_rev(&mut tally, rel, &text, &found, i, require);
        }
        if let Some(lake) = lake_for(options, rel) {
            read_back(&mut tally, rel, &text, lake);
        }
    }
    println!("{} files", files.len());
    for (what, n) in &tally.0 {
        println!("  {n:5}  {what}");
    }
}

/// Change the revision of one `require` and back.
fn set_rev(
    tally: &mut Tally,
    rel: &str,
    text: &str,
    found: &[LeanRequire],
    i: usize,
    require: &LeanRequire,
) {
    let Some(name) = &require.name else {
        println!(
            "{rel}:{}: set-rev: a `require` that is not at the start of a line",
            require.line
        );
        tally.count("set-rev", "a `require` with no name");
        return;
    };
    let name = name.plain();
    let old = require.rev.clone().unwrap_or_else(|| "v0.0.0".to_owned());
    let new = format!("{old}-zan\"\\");
    let edited = match set_lean_require_rev(FILE, text, &name, &old, &new) {
        Ok(edited) => edited,
        Err(e) => {
            let allowed = match e.reason {
                LeanRefusal::Several { .. } => true,
                LeanRefusal::UnknownRequire => found.iter().any(|r| r.name.is_none()),
                _ => false,
            };
            if require.rev.is_some() && !allowed {
                tally.problem(rel, "set-rev", &format!("refused: {e}"));
            } else {
                println!("{rel}: set-rev: {e}");
                tally.count("set-rev", reason(&e.reason));
            }
            return;
        }
    };
    if require.rev.is_none() {
        tally.problem(
            rel,
            "set-rev",
            "changed a revision that is not a plain string",
        );
        return;
    }
    let mut want = found.to_vec();
    want[i].rev = Some(new.clone());
    let changed: Vec<usize> = text
        .lines()
        .zip(edited.text.lines())
        .enumerate()
        .filter(|(_, (a, b))| a != b)
        .map(|(n, _)| n + 1)
        .collect();
    if changed != [edited.line] || text.lines().count() != edited.text.lines().count() {
        tally.problem(rel, "set-rev", &format!("changed lines {changed:?}"));
    } else if lean_requires(&edited.text).as_deref() != Some(&want[..]) {
        tally.problem(rel, "set-rev", "zan reads other requires after the edit");
    } else {
        match set_lean_require_rev(FILE, &edited.text, &name, &new, &old) {
            Ok(back) if back.text == text => tally.count("set-rev", "changed, and back"),
            Ok(_) => tally.problem(rel, "set-rev", "the change back gives other bytes"),
            Err(e) => tally.problem(rel, "set-rev", &format!("the change back failed: {e}")),
        }
    }
}

/// Add the `require` lines of `zan add` at the end of the file and read
/// them back.
fn read_back(tally: &mut Tally, rel: &str, text: &str, lake: LakeVersion) {
    let sources = [
        (
            "reservoir",
            NewSource::Reservoir {
                scope: "leanprover-community".to_owned(),
                pin: Pin::Rev("v4.37.0".to_owned()),
            },
        ),
        (
            "git",
            NewSource::Git {
                url: "https://github.com/leanprover-community/batteries".to_owned(),
                rev: Some("v4.37.0".to_owned()),
                sub_dir: None,
            },
        ),
    ];
    for (what, source) in sources {
        let what = format!("add-{what}");
        let new = NewRequire {
            name: "zan_probe".to_owned(),
            source,
        };
        let Ok(line) = lean_require_line(&new, lake) else {
            tally.count(&what, "the Lake release cannot read it");
            continue;
        };
        let sep = if text.is_empty() || text.ends_with('\n') {
            ""
        } else {
            "\n"
        };
        let added = format!("{text}{sep}{line}\n");
        let found = lean_requires(&added).unwrap_or_default();
        let ok = found.last().is_some_and(|r| {
            r.name.as_ref().is_some_and(|n| n.plain() == "zan_probe")
                && r.rev.as_deref() == Some("v4.37.0")
        });
        if ok {
            tally.count(&what, "read back");
        } else {
            tally.problem(rel, &what, &format!("zan does not read back `{line}`"));
        }
    }
}

fn reason(reason: &LeanRefusal) -> &'static str {
    match reason {
        LeanRefusal::Unreadable { .. } => "refused: text with no end",
        LeanRefusal::NotFound => "refused: not found",
        LeanRefusal::Several { .. } => "refused: several requires of the name",
        LeanRefusal::UnknownRequire => "refused: a `require` with no name",
        LeanRefusal::Form => "refused: a form that zan does not edit",
        LeanRefusal::NotLiteral => "refused: not a plain string",
        LeanRefusal::NoRevision { .. } => "refused: no revision",
        LeanRefusal::OtherRevision { .. } => "refused: another revision",
    }
}
