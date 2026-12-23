//! `zan why-rebuild MODULE`: the one input that makes `lake build` build
//! a module again.
//!
//! The command loads the workspace as `zan plan` does, computes the trace
//! of the module and of its imports with `zan_trace::trace_workspace`, and
//! names the first input that is not the same as in the trace on the disk:
//! the toolchain, the source file, an option, another setting of the
//! module, or the artifacts of an import. If Lake must build an import
//! first, the command follows the import until the input is not an import,
//! and shows the chain. It never guesses: if zan does not know, the answer
//! says what zan does not know and why. A trace from the Mathlib cache has
//! only the `depHash`, so zan cannot name the old value of an input there.
//!
//! It uses no network and writes nothing in the build directories.

use std::io::{self, Write as _};
use std::path::Path;
use std::process::ExitCode;

use zan_cli::args::{GlobalArgs, WhyRebuildArgs};
use zan_errors::{Code, Diagnostic, Exit};
use zan_imports::{Name, Part};
use zan_output::{Event, Mode};
use zan_trace::{Target, Workspace};

use crate::Output;
use crate::checkout;
use crate::explain::Facts;

/// `zan why-rebuild MODULE`.
pub(crate) fn run(args: &WhyRebuildArgs, global: &GlobalArgs, out: &Output) -> ExitCode {
    out.finish(why_rebuild(args, global, out))
}

fn why_rebuild(args: &WhyRebuildArgs, global: &GlobalArgs, out: &Output) -> Result<(), Diagnostic> {
    let project = crate::plan::load(global, "the command")?;
    let changes = checkout::changes(&project.ws, global)?;
    let mut loaded = project.loaded;
    checkout::mark(&mut loaded, &changes);
    let name = Name::parse(&args.module);
    if name.is_anonymous() || !has_module(&loaded.workspace, &name) {
        return Err(unknown_module(&loaded.workspace, &args.module));
    }
    loaded.workspace.targets = Some(vec![Target::Module(name.clone())]);
    let reports = zan_trace::trace_workspace(&loaded.workspace);
    let facts = Facts::new(&loaded, &reports, &project.root);
    let answer = facts.explain(&name);
    let error = answer.away().map(|module| {
        let names: Vec<&Name> = reports
            .iter()
            .filter(|r| r.module == *module)
            .filter_map(|r| r.package.as_ref())
            .collect();
        checkout::error(&project.ws, &changes, &names, global)
    });
    let exit = error
        .as_ref()
        .map_or(Exit::Success, Diagnostic::exit_status);
    if out.mode() == Mode::Json {
        let event = Event::new("result", out.elapsed_ms())
            .field("ok", error.is_none())
            .field("exit_code", exit.code())
            .field("elapsed_ms", out.elapsed_ms())
            .field("data", answer.to_json());
        out.event(&event);
    } else {
        let _ = io::stdout().lock().write_all(answer.to_text().as_bytes());
    }
    error.map_or(Ok(()), Err)
}

/// Whether a library of the workspace has the module, and the source file
/// of the module is there. Lake fails for a module with no source file.
fn has_module(ws: &Workspace, name: &Name) -> bool {
    let parts: Vec<String> = name.parts().iter().map(part_text).collect();
    let Some((last, dirs)) = parts.split_last() else {
        return false;
    };
    ws.packages.iter().flat_map(|p| &p.libs).any(|l| {
        let dir = dirs.iter().fold(l.src_dir.clone(), |d, p| d.join(p));
        l.is_buildable(name) && dir.join(format!("{last}.lean")).is_file()
    })
}

/// The error for a name that no library has, with the nearest module name
/// of the workspace.
fn unknown_module(ws: &Workspace, text: &str) -> Diagnostic {
    let names = module_names(ws);
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    let diagnostic = Diagnostic::new(
        Code::UnknownTarget,
        format!("no library of the workspace has the module `{text}`"),
    );
    match zan_lakefile::nearest(text, &names) {
        Some(near) => diagnostic.hint(format!("Did you mean {near}?")),
        None => diagnostic.hint("Run `zan plan` to see the modules of the build"),
    }
}

/// The modules of the source files of the libraries: each root, and each
/// `.lean` file under the directory of a root.
fn module_names(ws: &Workspace) -> Vec<String> {
    let mut out = Vec::new();
    for lib in ws.packages.iter().flat_map(|p| &p.libs) {
        let mut names = Vec::new();
        for root in &lib.roots {
            names.push(root.clone());
            let parts: Vec<String> = root.parts().iter().map(part_text).collect();
            let dir = parts.iter().fold(lib.src_dir.clone(), |d, p| d.join(p));
            walk(&dir, &parts, &mut names);
        }
        out.extend(
            names
                .into_iter()
                .filter(|n| lib.is_buildable(n))
                .map(|n| n.to_string()),
        );
    }
    out.sort();
    out.dedup();
    out
}

fn part_text(part: &Part) -> String {
    match part {
        Part::Str(s) | Part::Num(s) => s.clone(),
    }
}

/// The modules of the `.lean` files under `dir`. A directory that cannot
/// be read gives no modules. A link to a directory is not followed, so a
/// link loop cannot make the walk long.
fn walk(dir: &Path, prefix: &[String], out: &mut Vec<Name>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(file) = path.file_name().and_then(|f| f.to_str()) else {
            continue;
        };
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_dir() {
            let mut parts = prefix.to_vec();
            parts.push(file.to_owned());
            walk(&path, &parts, out);
        } else if let Some(stem) = file.strip_suffix(".lean") {
            let mut parts = prefix.to_vec();
            parts.push(stem.to_owned());
            out.push(Name::from_strs(parts));
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn the_walk_does_not_follow_a_link_to_a_directory() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("A");
        std::fs::create_dir_all(root.join("B")).unwrap();
        std::fs::write(root.join("B/C.lean"), "").unwrap();
        std::fs::write(dir.path().join("D.lean"), "").unwrap();
        symlink(&root, root.join("B/Loop")).unwrap();
        symlink(&root, root.join("Loop")).unwrap();
        symlink(dir.path().join("D.lean"), root.join("D.lean")).unwrap();
        let mut names = Vec::new();
        walk(&root, &["A".to_owned()], &mut names);
        let mut names: Vec<String> = names.iter().map(ToString::to_string).collect();
        names.sort();
        assert_eq!(names, ["A.B.C", "A.D"]);
    }
}
