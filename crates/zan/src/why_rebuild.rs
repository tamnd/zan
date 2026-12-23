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

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::io::{self, Write as _};
use std::path::Path;
use std::process::ExitCode;
use std::time::SystemTime;

use serde_json::{Value, json};
use zan_cli::args::{GlobalArgs, WhyRebuildArgs};
use zan_errors::{Code, Diagnostic, Exit};
use zan_imports::{Name, Part};
use zan_output::{Event, Mode};
use zan_trace::{
    Action, Class, Difference, InputValue, Library, Report, Restore, Target, TraceFile, Unknown,
    Workspace,
};

use crate::Output;

/// The captions of the module settings in a trace, and the names that the
/// answer gives them.
const SETTINGS: &[(&str, &str)] = &[
    ("isModule: ", "isModule"),
    ("Module.name: ", "the module name"),
    ("Package.id?: ", "the package id"),
    ("Module.leanArgs: ", "leanArgs"),
];

/// `zan why-rebuild MODULE`.
pub(crate) fn run(args: &WhyRebuildArgs, global: &GlobalArgs, out: &Output) -> ExitCode {
    out.finish(why_rebuild(args, global, out))
}

fn why_rebuild(args: &WhyRebuildArgs, global: &GlobalArgs, out: &Output) -> Result<(), Diagnostic> {
    let project = crate::plan::load(global, "the command")?;
    let mut loaded = project.loaded;
    let name = Name::parse(&args.module);
    if name.is_anonymous() || !has_module(&loaded.workspace, &name) {
        return Err(unknown_module(&loaded.workspace, &args.module));
    }
    loaded.workspace.targets = Some(vec![Target::Module(name.clone())]);
    let reports = zan_trace::trace_workspace(&loaded.workspace);
    let facts = Facts {
        loaded: &loaded,
        by_name: reports.iter().map(|r| (&r.module, r)).collect(),
        root: &project.root,
    };
    let answer = facts.explain(&name);
    if out.mode() == Mode::Json {
        let event = Event::new("result", out.elapsed_ms())
            .field("ok", true)
            .field("exit_code", Exit::Success.code())
            .field("elapsed_ms", out.elapsed_ms())
            .field("data", answer.to_json());
        out.event(&event);
    } else {
        let _ = io::stdout().lock().write_all(answer.to_text().as_bytes());
    }
    Ok(())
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

/// One module of the chain, and what Lake does with it.
struct Link {
    module: Name,
    /// `up-to-date`, `builds`, `restores`, `may-build`, `mismatch` or
    /// `unknown`.
    action: &'static str,
}

/// The input that makes Lake build the last module of the chain, or why
/// zan does not know it.
#[derive(Debug, Default)]
struct Cause {
    /// `toolchain`, `source`, `option`, `setting`, `imports`,
    /// `import-artifacts`, `extra-dep`, `libs`, `platform`, `inputs`,
    /// `dep-hash`, `no-trace`, `artifact`, `build`, `restore`, `download`,
    /// `mismatch` or `unknown`.
    kind: &'static str,
    /// The input, such as the path of the source file or an option name.
    input: String,
    /// The value in the trace on the disk, if zan knows it.
    recorded: Option<String>,
    /// The value now, if zan knows it.
    current: Option<String>,
    /// The sentence of the answer, such as "its source file changed".
    text: String,
    /// For `unknown`: the kind of the reason, as in `zan plan`.
    unknown: Option<&'static str>,
}

/// The answer: the chain from the module to the module whose own input
/// changed, and that input. No cause means that the module is up to date.
struct Answer {
    chain: Vec<Link>,
    cause: Option<Cause>,
}

/// What the next step of the chain is.
enum Step {
    UpToDate,
    Cause(Cause),
    Import(Name),
}

/// What the answer reads.
struct Facts<'a> {
    loaded: &'a zan_plan::Loaded,
    by_name: HashMap<&'a Name, &'a Report>,
    root: &'a Path,
}

impl Facts<'_> {
    fn explain(&self, name: &Name) -> Answer {
        let mut chain = Vec::new();
        let mut seen = HashSet::new();
        let mut current = name.clone();
        loop {
            let Some(report) = self.by_name.get(&current) else {
                let cause = unknown_cause(
                    "missing",
                    format!("zan did not compute the trace of {current}"),
                );
                return Answer {
                    chain,
                    cause: Some(cause),
                };
            };
            chain.push(Link {
                module: current.clone(),
                action: action_name(&report.action),
            });
            seen.insert(current.clone());
            match self.step(report) {
                Step::UpToDate => return Answer { chain, cause: None },
                Step::Cause(cause) => {
                    return Answer {
                        chain,
                        cause: Some(cause),
                    };
                }
                Step::Import(next) if seen.contains(&next) => {
                    let cause = unknown_cause(
                        "cycle",
                        format!("{next} is in an import cycle or imports one"),
                    );
                    return Answer {
                        chain,
                        cause: Some(cause),
                    };
                }
                Step::Import(next) => current = next,
            }
        }
    }

    /// The cause for one module, or the import to follow.
    fn step(&self, r: &Report) -> Step {
        if r.action == Action::UpToDate {
            return Step::UpToDate;
        }
        let download = r.package.as_ref().and_then(|p| self.loaded.download(p));
        if let (Some(why), Some(package)) = (download, &r.package) {
            return Step::Cause(Cause {
                kind: "download",
                input: package.to_string(),
                text: format!("{why}, and zan does not know what that build has"),
                ..Cause::default()
            });
        }
        match (&r.action, &r.class) {
            (Action::Restores(restore), _) => Step::Cause(restored(restore)),
            (Action::Mismatch(why), _) => Step::Cause(Cause {
                kind: "mismatch",
                input: why.clone(),
                text: why.clone(),
                ..Cause::default()
            }),
            (_, Class::Differs(d) | Class::Recorded(Some(d))) => self.difference(r, d),
            (Action::Builds(_), Class::NoTrace) => {
                let path = r
                    .trace
                    .as_deref()
                    .map_or_else(String::new, |p| self.shown(p));
                Step::Cause(Cause {
                    kind: "no-trace",
                    text: format!("it has no trace file ({path})"),
                    input: path,
                    ..Cause::default()
                })
            }
            (Action::Builds(why), Class::SameTree | Class::SameDepHash) => Step::Cause(Cause {
                kind: "artifact",
                input: why.clone(),
                text: format!("its trace is the same, but {why}"),
                ..Cause::default()
            }),
            (Action::Builds(why), _) => Step::Cause(Cause {
                kind: "build",
                input: why.clone(),
                text: why.clone(),
                ..Cause::default()
            }),
            (Action::MayBuild(names), _) => match names.first() {
                Some(name) => self.import(name),
                None => Step::Cause(unknown_cause("import", "an import may change".to_owned())),
            },
            (Action::Unknown(Unknown::Import(text)), _)
            | (_, Class::Unknown(Unknown::Import(text))) => {
                if let Some(name) = self.named_import(text) {
                    self.import(&name)
                } else {
                    let why = Unknown::Import(text.clone());
                    Step::Cause(unknown_cause(why.kind(), why.to_string()))
                }
            }
            (Action::Unknown(why), _) => Step::Cause(unknown_cause(why.kind(), why.to_string())),
            (Action::UpToDate, _) => Step::UpToDate,
        }
    }

    /// Follow an import that Lake builds, restores or may build first.
    fn import(&self, name: &Name) -> Step {
        match self.by_name.get(name) {
            Some(r) if r.action != Action::UpToDate => Step::Import(name.clone()),
            _ => Step::Cause(unknown_cause(
                "import",
                format!("zan does not know what Lake does with the import {name}"),
            )),
        }
    }

    /// The module at the start of the text of an unknown import, such as
    /// "Mathlib.Order.Basic builds".
    fn named_import(&self, text: &str) -> Option<Name> {
        self.by_name
            .keys()
            .filter(|n| {
                text.strip_prefix(&n.to_string())
                    .is_some_and(|rest| rest.starts_with(' '))
            })
            .max_by_key(|n| n.to_string().len())
            .map(|n| (*n).clone())
    }

    /// The cause from the first difference of the traces.
    fn difference(&self, r: &Report, d: &Difference) -> Step {
        if d.path == ["depHash"] {
            return Step::Cause(dep_hash(r, d));
        }
        // A difference of captions or of the number of inputs, else of the
        // hash of the last input of the path.
        let captions = is_caption(&d.ours) || is_caption(&d.disk);
        let (ours, disk, parents) = if captions {
            (side(&d.ours), side(&d.disk), &d.path[..])
        } else {
            let last = d.path.last().cloned();
            (
                last.clone(),
                last,
                &d.path[..d.path.len().saturating_sub(1)],
            )
        };
        // Whether the input is under the node with this caption, or is the
        // node itself and has other inputs.
        let under = |caption: &str| {
            parents.iter().any(|p| p == caption) || (!captions && ours.as_deref() == Some(caption))
        };
        if under("imports") || under("imports (leanir)") {
            return self.import_input(r, captions, ours.as_deref(), disk.as_deref(), d);
        }
        let extra_dep = parents
            .iter()
            .chain(ours.iter())
            .chain(disk.iter())
            .any(|c| c.ends_with(":extraDep"));
        if extra_dep {
            return Step::Cause(Cause {
                kind: "extra-dep",
                input: ours.or(disk).unwrap_or_default(),
                text: "the extra dependency targets of its library changed".to_owned(),
                ..values(d, captions)
            });
        }
        if under("libs") {
            return Step::Cause(Cause {
                kind: "libs",
                input: ours.or(disk).unwrap_or_default(),
                text: "its native libraries changed".to_owned(),
                ..values(d, captions)
            });
        }
        if under("options") {
            return Step::Cause(self.option(r, d, captions));
        }
        let Some(caption) = ours.clone().or_else(|| disk.clone()) else {
            return Step::Cause(unknown_cause("trace", format!("the trace differs: {d}")));
        };
        if caption.starts_with("Lean ") {
            return Step::Cause(Cause {
                kind: "toolchain",
                input: "toolchain".to_owned(),
                recorded: disk,
                current: ours,
                text: "its toolchain differs".to_owned(),
                unknown: None,
            });
        }
        if let Some((prefix, what)) = SETTINGS.iter().find(|(p, _)| caption.starts_with(p)) {
            let value =
                |c: Option<String>| c.map(|c| c.strip_prefix(prefix).unwrap_or(&c).to_owned());
            return Step::Cause(Cause {
                kind: "setting",
                input: prefix.trim_end_matches(": ").to_owned(),
                recorded: value(disk),
                current: value(ours),
                text: format!("{what} changed"),
                unknown: None,
            });
        }
        if self.loaded.workspace.platform_target.as_deref() == Some(caption.as_str()) {
            return Step::Cause(Cause {
                kind: "platform",
                input: caption,
                text: "the platform of the toolchain changed".to_owned(),
                ..values(d, captions)
            });
        }
        if !captions && parents.is_empty() {
            let path = self.shown(Path::new(&caption));
            let ago = modified_ago(Path::new(&caption))
                .map_or_else(String::new, |a| format!(", modified {a}"));
            return Step::Cause(Cause {
                kind: "source",
                text: format!("its source file changed ({path}{ago})"),
                input: path,
                recorded: Some(d.disk.clone()),
                current: Some(d.ours.clone()),
                unknown: None,
            });
        }
        Step::Cause(Cause {
            kind: "inputs",
            input: caption,
            text: "its trace has other inputs".to_owned(),
            ..values(d, captions)
        })
    }

    /// A difference inside the imports: an import that was added, removed
    /// or moved, or an import with other artifacts.
    fn import_input(
        &self,
        r: &Report,
        captions: bool,
        ours: Option<&str>,
        disk: Option<&str>,
        d: &Difference,
    ) -> Step {
        let caption = ours.or(disk).unwrap_or_default().to_owned();
        if captions || caption.starts_with("imports") {
            return Step::Cause(Cause {
                kind: "imports",
                input: "imports".to_owned(),
                text: "its imports changed".to_owned(),
                ..values(d, captions)
            });
        }
        let Some((module, transitive)) = import_of(&caption) else {
            return Step::Cause(Cause {
                kind: "imports",
                input: caption,
                text: "its imports changed".to_owned(),
                ..values(d, captions)
            });
        };
        let report = self
            .by_name
            .values()
            .find(|x| x.module.to_string() == module);
        if let Some(next) = report.filter(|x| x.action != Action::UpToDate) {
            return Step::Import(next.module.clone());
        }
        let what = if transitive {
            format!("the imports of its import {module} have other artifacts")
        } else {
            format!("its import {module} has other artifacts")
        };
        let after = if report.is_some() {
            format!(
                ": Lake built them again after the last build of {}",
                r.module
            )
        } else {
            String::new()
        };
        Step::Cause(Cause {
            kind: "import-artifacts",
            input: caption,
            text: format!("{what}{after}"),
            ..values(d, captions)
        })
    }

    /// The first option that was added, removed or changed: the options of
    /// the library now against the options in the trace on the disk.
    fn option(&self, r: &Report, d: &Difference, captions: bool) -> Cause {
        let changed = self
            .library(r)
            .zip(recorded_options(r))
            .and_then(|(lib, recorded)| {
                let current: Vec<(String, String)> = lib
                    .options
                    .iter()
                    .filter_map(|(name, value)| flag(&format!("-D{name}={}", value.cli_value())))
                    .collect();
                first_option_change(&current, &recorded)
            });
        let Some((name, recorded, current)) = changed else {
            return Cause {
                kind: "option",
                input: "options".to_owned(),
                text: "its options changed".to_owned(),
                ..values(d, captions)
            };
        };
        let text = match (&recorded, &current) {
            (None, _) => format!("the option {name} is new"),
            (_, None) => format!("the option {name} is not set now"),
            _ => format!("the option {name} changed"),
        };
        Cause {
            kind: "option",
            input: name,
            recorded,
            current,
            text,
            unknown: None,
        }
    }

    /// The library of the module.
    fn library(&self, r: &Report) -> Option<&Library> {
        let (package, library) = (r.package.as_ref()?, r.library.as_ref()?);
        let pkg = self
            .loaded
            .workspace
            .packages
            .iter()
            .find(|p| &p.name == package)?;
        pkg.libs.iter().find(|l| &l.name == library)
    }

    /// A path relative to the root of the workspace, if it is in it.
    fn shown(&self, path: &Path) -> String {
        path.strip_prefix(self.root)
            .unwrap_or(path)
            .display()
            .to_string()
    }
}

/// The options in the trace on the disk, as names and values.
fn recorded_options(r: &Report) -> Option<Vec<(String, String)>> {
    let file = read_trace(r)?;
    let options = file.inputs.iter().find(|i| i.caption == "options")?;
    let InputValue::Inputs(inputs) = &options.value else {
        return Some(Vec::new());
    };
    Some(inputs.iter().filter_map(|i| flag(&i.caption)).collect())
}

/// The `depHash` differs, and no input of the tree does.
fn dep_hash(r: &Report, d: &Difference) -> Cause {
    let no_inputs = read_trace(r).is_some_and(|f| f.inputs.is_empty());
    let text = if no_inputs {
        "its depHash differs, and the recorded trace has no inputs, only the depHash, \
         so zan cannot name the input that changed"
    } else {
        "its depHash differs, and each input of the recorded trace is the same"
    };
    Cause {
        kind: "dep-hash",
        input: "depHash".to_owned(),
        recorded: Some(d.disk.clone()),
        current: Some(d.ours.clone()),
        text: text.to_owned(),
        unknown: None,
    }
}

fn action_name(action: &Action) -> &'static str {
    match action {
        Action::UpToDate => "up-to-date",
        Action::Builds(_) => "builds",
        Action::Restores(_) => "restores",
        Action::MayBuild(_) => "may-build",
        Action::Mismatch(_) => "mismatch",
        Action::Unknown(_) => "unknown",
    }
}

fn restored(restore: &Restore) -> Cause {
    let (input, text) = match restore {
        Restore::Archive(p, _) => (p.clone(), format!("Lake unpacks {}", p.display())),
        Restore::Cache(p, _) => (
            p.clone(),
            format!(
                "Lake restores its artifacts from its artifact cache ({})",
                p.display()
            ),
        ),
    };
    Cause {
        kind: "restore",
        input: input.display().to_string(),
        text,
        ..Cause::default()
    }
}

fn unknown_cause(kind: &'static str, why: String) -> Cause {
    Cause {
        kind: "unknown",
        input: kind.to_owned(),
        text: why,
        unknown: Some(kind),
        ..Cause::default()
    }
}

/// The recorded and current values of a difference: the captions, or the
/// hashes.
fn values(d: &Difference, captions: bool) -> Cause {
    let get = |s: &str| {
        if captions {
            side(s)
        } else {
            Some(s.to_owned())
        }
    };
    Cause {
        recorded: get(&d.disk),
        current: get(&d.ours),
        ..Cause::default()
    }
}

/// Whether a side of a difference is a caption or "no input", not a hash.
fn is_caption(text: &str) -> bool {
    text.starts_with('"') || text == "no input"
}

/// The caption of a side of a difference of captions, or `None` for "no
/// input".
fn side(text: &str) -> Option<String> {
    if text == "no input" {
        return None;
    }
    Some(serde_json::from_str(text).unwrap_or_else(|_| text.trim_matches('"').to_owned()))
}

/// The module of a caption of an import input, and whether the input is
/// the transitive imports of the module.
fn import_of(caption: &str) -> Option<(&str, bool)> {
    if let Some(at) = caption.find(" transitive imports (") {
        return Some((&caption[..at], true));
    }
    let at = caption.rfind(":import")?;
    let kind = &caption[at + 1..];
    let known = [
        "importArts",
        "importArts (meta)",
        "importArts (leanir)",
        "importAllArts",
    ];
    known.contains(&kind).then(|| (&caption[..at], false))
}

/// `-Dname=value` as the name and the value.
fn flag(caption: &str) -> Option<(String, String)> {
    let (name, value) = caption.strip_prefix("-D")?.split_once('=')?;
    Some((name.to_owned(), value.to_owned()))
}

/// The first option that is new, changed or not set now, with its
/// recorded and current values.
fn first_option_change(
    current: &[(String, String)],
    recorded: &[(String, String)],
) -> Option<(String, Option<String>, Option<String>)> {
    let find = |list: &[(String, String)], name: &str| {
        list.iter().find(|(n, _)| n == name).map(|(_, v)| v.clone())
    };
    let changed = current.iter().find_map(|(name, value)| {
        let old = find(recorded, name);
        (old.as_ref() != Some(value)).then(|| (name.clone(), old, Some(value.clone())))
    });
    changed.or_else(|| {
        recorded
            .iter()
            .find(|(name, _)| find(current, name).is_none())
            .map(|(name, value)| (name.clone(), Some(value.clone()), None))
    })
}

fn read_trace(r: &Report) -> Option<TraceFile> {
    let bytes = std::fs::read(r.trace.as_ref()?).ok()?;
    TraceFile::parse(&bytes).ok()
}

/// How long ago the file changed, such as "4 minutes ago".
fn modified_ago(path: &Path) -> Option<String> {
    let modified = std::fs::metadata(path).ok()?.modified().ok()?;
    let secs = SystemTime::now().duration_since(modified).ok()?.as_secs();
    let (n, unit) = match secs {
        0..60 => (secs, "second"),
        60..3600 => (secs / 60, "minute"),
        3600..86_400 => (secs / 3600, "hour"),
        _ => (secs / 86_400, "day"),
    };
    let s = if n == 1 { "" } else { "s" };
    Some(format!("{n} {unit}{s} ago"))
}

impl Answer {
    fn verdict(&self) -> &'static str {
        match self.chain.first().map(|l| l.action) {
            Some("up-to-date") => "up-to-date",
            Some("builds") => "rebuilds",
            Some("may-build") => "may-rebuild",
            Some("restores") => "restores",
            _ => "unknown",
        }
    }

    fn to_json(&self) -> Value {
        let chain: Vec<Value> = self
            .chain
            .iter()
            .map(|l| json!({"module": l.module.to_string(), "action": l.action}))
            .collect();
        let cause = self.cause.as_ref().map(|c| {
            json!({
                "kind": c.kind,
                "input": c.input,
                "recorded": c.recorded,
                "current": c.current,
                "text": c.text,
                "unknown_kind": c.unknown,
            })
        });
        json!({
            "module": self.chain.first().map(|l| l.module.to_string()),
            "verdict": self.verdict(),
            "chain": chain,
            "cause": cause,
        })
    }

    fn to_text(&self) -> String {
        let Some(cause) = &self.cause else {
            let module = self.chain.first().map(|l| l.module.to_string());
            return format!("{} is up to date.\n", module.unwrap_or_default());
        };
        let mut out = String::new();
        let last = self.chain.len().saturating_sub(1);
        for (i, link) in self.chain.iter().enumerate() {
            let indent = "  ".repeat(i);
            let m = &link.module;
            let line = if i < last {
                match link.action {
                    "builds" => format!("{m} rebuilds because an import changed:"),
                    "may-build" => format!("{m} may rebuild because an import may change:"),
                    _ => format!("zan does not know if {m} rebuilds because of an import:"),
                }
            } else {
                match link.action {
                    "builds" => format!("{m} rebuilds because {}", cause.text),
                    "may-build" => format!("{m} may rebuild because {}", cause.text),
                    "restores" => format!("{m} does not rebuild: {}", cause.text),
                    _ => format!("zan does not know if {m} rebuilds: {}", cause.text),
                }
            };
            let _ = writeln!(out, "{indent}{line}");
        }
        let indent = "  ".repeat(self.chain.len());
        let shown = |v: &Option<String>| v.clone().unwrap_or_else(|| "(not set)".to_owned());
        if cause.recorded.is_some() || cause.current.is_some() {
            let _ = writeln!(out, "{indent}recorded: {}", shown(&cause.recorded));
            let _ = writeln!(out, "{indent}current: {}", shown(&cause.current));
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_module_of_an_import_input() {
        assert_eq!(import_of("A.B:importArts"), Some(("A.B", false)));
        assert_eq!(import_of("A.B:importAllArts"), Some(("A.B", false)));
        assert_eq!(import_of("A:importArts (meta)"), Some(("A", false)));
        assert_eq!(
            import_of("A.B transitive imports (public)"),
            Some(("A.B", true))
        );
        assert_eq!(import_of("A.B:olean"), None);
        assert_eq!(import_of("imports"), None);
    }

    #[test]
    fn a_side_of_a_difference() {
        assert!(is_caption("\"-Dx=1\""));
        assert!(is_caption("no input"));
        assert!(!is_caption("0123456789abcdef"));
        assert_eq!(side("\"-Dx=1\""), Some("-Dx=1".to_owned()));
        assert_eq!(side("no input"), None);
        assert_eq!(
            flag("-Dpp.all=true"),
            Some(("pp.all".into(), "true".into()))
        );
        assert_eq!(flag("isModule: true"), None);
    }

    #[test]
    fn the_first_option_change() {
        let list = |items: &[(&str, &str)]| -> Vec<(String, String)> {
            items
                .iter()
                .map(|(n, v)| ((*n).to_owned(), (*v).to_owned()))
                .collect()
        };
        let old = list(&[("a", "1"), ("c", "3")]);
        let some = |s: &str| Some(s.to_owned());
        assert_eq!(
            first_option_change(&list(&[("a", "1"), ("b", "2"), ("c", "3")]), &old),
            Some(("b".to_owned(), None, some("2")))
        );
        assert_eq!(
            first_option_change(&list(&[("a", "1")]), &old),
            Some(("c".to_owned(), some("3"), None))
        );
        assert_eq!(
            first_option_change(&list(&[("a", "2"), ("c", "3")]), &old),
            Some(("a".to_owned(), some("1"), some("2")))
        );
        assert_eq!(first_option_change(&old, &old), None);
    }

    fn answer(chain: &[(&str, &'static str)], cause: Option<Cause>) -> Answer {
        Answer {
            chain: chain
                .iter()
                .map(|(m, a)| Link {
                    module: Name::parse(m),
                    action: a,
                })
                .collect(),
            cause,
        }
    }

    #[test]
    fn the_text_of_a_chain() {
        let cause = Cause {
            kind: "source",
            input: "C.lean".to_owned(),
            recorded: Some("1111111111111111".to_owned()),
            current: Some("2222222222222222".to_owned()),
            text: "its source file changed (C.lean)".to_owned(),
            unknown: None,
        };
        let a = answer(
            &[("A", "may-build"), ("B", "may-build"), ("C", "builds")],
            Some(cause),
        );
        assert_eq!(
            a.to_text(),
            "A may rebuild because an import may change:\n  \
             B may rebuild because an import may change:\n    \
             C rebuilds because its source file changed (C.lean)\n      \
             recorded: 1111111111111111\n      current: 2222222222222222\n"
        );
        assert_eq!(a.verdict(), "may-rebuild");
        let json = a.to_json();
        assert_eq!(json["cause"]["kind"], "source");
        assert_eq!(json["chain"][2]["module"], "C");
    }

    #[cfg(unix)]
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

    #[test]
    fn an_up_to_date_module() {
        let a = answer(&[("A", "up-to-date")], None);
        assert_eq!(a.to_text(), "A is up to date.\n");
        assert_eq!(a.to_json()["verdict"], "up-to-date");
        assert_eq!(a.to_json()["cause"], Value::Null);
    }
}
