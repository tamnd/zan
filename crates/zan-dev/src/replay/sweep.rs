//! The sweep of `zan-dev replay-setup-file --sweep ROUNDS`: many files, few
//! requests for each.
//!
//! Each round takes a source of the project at random and asks the proxy
//! and Lake for it in the first state of the project. Then it makes one
//! edit: the body of the file, an import in the file, the lakefile, or the
//! body of a module of the project that the file imports, directly or not.
//! After the edit it asks for the file, for a module that imports the
//! edited module, and for a module that does not import it. Then it undoes
//! the edit.
//!
//! A round is bounded or unbounded, at random. In a bounded round, at most
//! `--bound` modules of the project import the edited module (default
//! [`BOUND`]), and the requests build, so Lake builds at most that many
//! modules again. The lakefile edit of a bounded round is a comment, which
//! changes no option. In an unbounded round, the edited module can be
//! anywhere in the import graph, the lakefile edit is an option if the
//! lakefile is `lakefile.toml`, and the requests are `--no-build`: Lake
//! builds nothing, and must fail or name what is missing. A wrong answer
//! that takes a module as up to date does the most harm after these edits.
//!
//! Each request waits until [`SETTLE`](super::SETTLE) has passed since the
//! last write to the project, so that the native path does not decline for
//! a file that changed just before. The records have the kind of the round:
//! `clean` for the request before the edit, and `bounded` or `unbounded`
//! for the requests after it.

use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::hash::{DefaultHasher, Hash as _, Hasher as _};
use std::path::PathBuf;
use std::time::Instant;

use super::{
    At, Event, Options, Project, Request, Result, Rng, Runner, Seal, Tally, measure, parse_header,
    warn_peak, zan_settled,
};

/// The default of `--bound`.
pub(super) const BOUND: usize = 50;

/// The kind of edit in the record of a request before the edit.
const CLEAN: &str = "clean";
/// The kind of edit in the records of a bounded round.
const BOUNDED: &str = "bounded";
/// The kind of edit in the records of an unbounded round.
const UNBOUNDED: &str = "unbounded";

/// How many random modules a round tries for an import or for a module
/// that does not import the edited one.
const TRIES: usize = 20;

/// The modules of the project that import each module directly.
type Importers = BTreeMap<String, Vec<String>>;

/// An edit of a round.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Edit {
    /// The body of the module: the file itself, or a module that it
    /// imports.
    Body(String),
    /// An import of the second module in the first.
    Import(String, String),
    /// The comment ([`Event::Lakefile`]) or the option ([`Event::Options`])
    /// of the lakefile.
    Lakefile(Event),
}

impl Edit {
    /// The edited module, or `None` for the lakefile.
    fn module(&self) -> Option<&str> {
        match self {
            Edit::Body(module) | Edit::Import(module, _) => Some(module),
            Edit::Lakefile(_) => None,
        }
    }

    /// The name of the edit for the counts, such as `bounded body`. A body
    /// edit of a module other than the file of the round is a
    /// `dependency`.
    fn name(&self, file: &str, bounded: bool) -> &'static str {
        match (self, bounded) {
            (Edit::Body(module), true) if module == file => "bounded body",
            (Edit::Body(module), false) if module == file => "unbounded body",
            (Edit::Body(_), true) => "bounded dependency",
            (Edit::Body(_), false) => "unbounded dependency",
            (Edit::Import(..), true) => "bounded import",
            (Edit::Import(..), false) => "unbounded import",
            (Edit::Lakefile(Event::Options), true) => "bounded options",
            (Edit::Lakefile(Event::Options), false) => "unbounded options",
            (Edit::Lakefile(_), true) => "bounded lakefile",
            (Edit::Lakefile(_), false) => "unbounded lakefile",
        }
    }
}

impl Project {
    /// Make the edit `edit`, and return a description.
    fn apply(&mut self, edit: &Edit) -> Result<String> {
        match edit {
            Edit::Body(module) => {
                self.sources.get_mut(module).ok_or("no source")?.body = 1;
                self.write_source(module)?;
                Ok(format!("body {}", self.files[module].display()))
            }
            Edit::Import(module, other) => {
                self.sources.get_mut(module).ok_or("no source")?.import = Some(other.clone());
                self.write_source(module)?;
                Ok(format!(
                    "import {other} in {}",
                    self.files[module].display()
                ))
            }
            Edit::Lakefile(event) => Ok(self
                .change_lakefile(*event)?
                .ok_or("no lakefile edit is possible")?),
        }
    }

    /// Undo the edit `edit`.
    fn undo(&mut self, edit: &Edit) -> Result<()> {
        match edit {
            Edit::Body(module) => {
                self.sources.get_mut(module).ok_or("no source")?.body = 0;
                self.write_source(module)?;
            }
            Edit::Import(module, _) => {
                self.sources.get_mut(module).ok_or("no source")?.import = None;
                self.write_source(module)?;
            }
            Edit::Lakefile(event) => {
                self.change_lakefile(*event)?;
            }
        }
        Ok(())
    }

    /// The modules of the project that `module` imports, directly or not.
    fn dependencies(&self, module: &str) -> Vec<String> {
        let mut seen = BTreeSet::new();
        let mut todo = vec![module.to_owned()];
        while let Some(name) = todo.pop() {
            for import in self.imports.get(&name).into_iter().flatten() {
                if self.files.contains_key(import) && seen.insert(import.clone()) {
                    todo.push(import.clone());
                }
            }
        }
        seen.remove(module);
        seen.into_iter().collect()
    }

    /// A module that `module` can import: a source that does not import
    /// `module`, a module file if `module` is one, and not an import of
    /// `module` yet.
    fn import_for(&self, module: &str, rng: &mut Rng) -> Option<String> {
        let names: Vec<&String> = self.sources.keys().collect();
        (0..TRIES).find_map(|_| {
            let other = names[rng.below(names.len())];
            let fits = other != module
                && (!self.modules.contains(module) || self.modules.contains(other))
                && !self.imports[module].contains(other)
                && !self.reaches(other, module);
            fits.then(|| other.clone())
        })
    }
}

/// The modules of the project that import each module directly.
fn importers(project: &Project) -> Importers {
    let mut map = Importers::new();
    for (module, imports) in &project.imports {
        for import in imports {
            if project.files.contains_key(import) {
                map.entry(import.clone()).or_default().push(module.clone());
            }
        }
    }
    map
}

/// The modules that import `module`, directly or not, but no more than
/// `limit + 1` of them.
fn dependents(importers: &Importers, module: &str, limit: usize) -> BTreeSet<String> {
    let mut seen = BTreeSet::new();
    let mut todo = vec![module.to_owned()];
    while let Some(name) = todo.pop() {
        for importer in importers.get(&name).into_iter().flatten() {
            if seen.len() > limit {
                return seen;
            }
            if seen.insert(importer.clone()) {
                todo.push(importer.clone());
            }
        }
    }
    seen
}

/// An edit for a round on `file`, or `None` if 10 tries found none. In a
/// bounded round, at most `bound` modules import the edited module.
fn choose(
    project: &Project,
    importers: &Importers,
    file: &str,
    bounded: bool,
    bound: usize,
    rng: &mut Rng,
) -> Option<Edit> {
    let small = |module: &str| !bounded || dependents(importers, module, bound).len() <= bound;
    let is_toml = project.lakefile.extension().is_some_and(|e| e == "toml");
    for _ in 0..10 {
        match rng.below(4) {
            0 if small(file) => return Some(Edit::Body(file.to_owned())),
            1 if small(file) => {
                if let Some(other) = project.import_for(file, rng) {
                    return Some(Edit::Import(file.to_owned(), other));
                }
            }
            2 => {
                let event = if bounded || !is_toml {
                    Event::Lakefile
                } else {
                    Event::Options
                };
                return Some(Edit::Lakefile(event));
            }
            3 => {
                let below: Vec<String> = project
                    .dependencies(file)
                    .into_iter()
                    .filter(|module| project.sources.contains_key(module) && small(module.as_str()))
                    .collect();
                if !below.is_empty() {
                    return Some(Edit::Body(below[rng.below(below.len())].clone()));
                }
            }
            _ => {}
        }
    }
    None
}

/// The state of a sweep.
struct Sweep<'a> {
    project: &'a mut Project,
    runner: &'a mut Runner,
    tally: Tally,
    importers: Importers,
    /// The seal of the answer of Lake for each request in each state.
    answers: HashMap<(PathBuf, bool, u64, u64), Seal>,
    /// The end of the last write to the project.
    quiet: Instant,
    step: usize,
    /// The count of edits and undos.
    change: usize,
    warned: bool,
}

impl Sweep<'_> {
    /// Ask Lake, if it has no answer for this request in this state yet,
    /// and the proxy for `module`, and compare the answers.
    fn ask(&mut self, module: &str, no_build: bool, edit: &'static str) -> Result<()> {
        let request = Request {
            file: self.project.files[module].clone(),
            no_build,
        };
        let text = self.project.text_of(&request.file)?;
        let header = parse_header(&text).to_json_line();
        let mut hasher = DefaultHasher::new();
        header.hash(&mut hasher);
        let state = self.project.state();
        let key = (request.file.clone(), no_build, hasher.finish(), state);
        let tag = self.project.toolchain_now()?;
        let at = At {
            tag: &tag,
            change: self.change,
            state,
            content: self.project.content(),
            edit,
        };
        if let Entry::Vacant(entry) = self.answers.entry(key.clone()) {
            let (answer, run) = self.runner.lake(&request, &header)?;
            self.quiet = Instant::now();
            self.tally.lake_run(&request.file, run.wall);
            entry.insert(answer.seal());
        }
        let own_peak = measure::own_peak();
        warn_peak(&mut self.warned, own_peak, self.step);
        let (zan, run) = zan_settled(
            self.runner,
            &request,
            &header,
            &mut self.tally,
            &tag,
            Some(self.quiet),
        )?;
        self.quiet = Instant::now();
        self.tally
            .record(self.step, &request, at, &run.stderr, false);
        self.tally.count_run(&request.file, &run, own_peak, false);
        if self.answers[&key] != zan.seal() {
            let (fresh, lake_run) = self.runner.lake(&request, &header)?;
            self.quiet = Instant::now();
            self.tally.lake_run(&request.file, lake_run.wall);
            if fresh == zan {
                self.tally.refreshed += 1;
            } else {
                self.tally
                    .difference(self.step, &request, &fresh, zan, run.stderr);
            }
            self.answers.insert(key, fresh.seal());
        }
        self.step += 1;
        Ok(())
    }

    /// One round on a file at random.
    fn round(&mut self, rng: &mut Rng, bound: usize) -> Result<()> {
        let names: Vec<String> = self.project.sources.keys().cloned().collect();
        let file = names[rng.below(names.len())].clone();
        self.ask(&file, false, CLEAN)?;
        let bounded = rng.below(2) == 0;
        let kind = if bounded { BOUNDED } else { UNBOUNDED };
        let Some(edit) = choose(self.project, &self.importers, &file, bounded, bound, rng) else {
            *self.tally.events.entry("none").or_default() += 1;
            return Ok(());
        };
        let text = self.project.apply(&edit)?;
        *self
            .tally
            .events
            .entry(edit.name(&file, bounded))
            .or_default() += 1;
        self.tally
            .history
            .push(format!("{}: {kind} {text}", self.step));
        self.change += 1;
        self.quiet = Instant::now();
        self.ask(&file, !bounded, kind)?;
        let edited = edit.module().unwrap_or(file.as_str()).to_owned();
        let importers: Vec<String> = if bounded {
            self.importers.get(&edited).cloned().unwrap_or_default()
        } else {
            dependents(&self.importers, &edited, usize::MAX)
                .into_iter()
                .collect()
        };
        let importers: Vec<&String> = importers.iter().filter(|m| **m != file).collect();
        if let Some(importer) = importers.get(rng.below(importers.len())) {
            self.ask(importer, !bounded, kind)?;
        }
        let other = (0..TRIES).find_map(|_| {
            let other = &names[rng.below(names.len())];
            let apart = *other != file
                && edit
                    .module()
                    .is_none_or(|m| other != m && !self.project.reaches(other, m));
            apart.then(|| other.clone())
        });
        if let Some(other) = other {
            self.ask(&other, !bounded, kind)?;
        }
        self.project.undo(&edit)?;
        self.change += 1;
        self.quiet = Instant::now();
        Ok(())
    }
}

/// Run `options.sweep` rounds on `project`.
pub(super) fn sweep(
    options: &Options,
    project: &mut Project,
    runner: &mut Runner,
    rng: &mut Rng,
) -> Result<Tally> {
    let tally = Tally {
        start: project.state(),
        start_content: project.content(),
        ..Tally::default()
    };
    println!(
        "sweep: {} rounds over {} files, at most {} modules that import the edited module in a bounded round",
        options.sweep,
        project.sources.len(),
        options.bound,
    );
    let importers = importers(project);
    let mut sweep = Sweep {
        project,
        runner,
        tally,
        importers,
        answers: HashMap::new(),
        quiet: Instant::now(),
        step: 0,
        change: 0,
        warned: false,
    };
    for round in 0..options.sweep {
        sweep.round(rng, options.bound)?;
        if (round + 1) % 25 == 0 {
            eprintln!(
                "round {}/{}: {} requests, {} differences, Lake ran {} times",
                round + 1,
                options.sweep,
                sweep.step,
                sweep.tally.differences.len(),
                sweep.tally.lake.len(),
            );
        }
    }
    Ok(sweep.tally)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::super::tests::small_project;
    use super::*;

    /// The small project with `C`, which imports `B`, and `D`, which
    /// imports nothing.
    fn project() -> (tempfile::TempDir, Project) {
        let (dir, root) = small_project();
        fs::write(root.join("C.lean"), "import B\ndef c := b\n").unwrap();
        fs::write(root.join("D.lean"), "def d := 1\n").unwrap();
        let project = Project::open(&root, &[], None).unwrap();
        (dir, project)
    }

    #[test]
    fn the_graph_goes_both_ways() {
        let (_dir, project) = project();
        let importers = importers(&project);
        assert_eq!(project.dependencies("C"), ["A", "B"]);
        assert_eq!(project.dependencies("D"), Vec::<String>::new());
        let all = |module| dependents(&importers, module, usize::MAX);
        assert_eq!(all("A"), BTreeSet::from(["B".to_owned(), "C".to_owned()]));
        assert_eq!(all("C"), BTreeSet::new());
        // The search stops after one more than the limit.
        assert_eq!(dependents(&importers, "A", 0).len(), 1);
    }

    #[test]
    fn a_bounded_edit_has_few_importers() {
        let (_dir, project) = project();
        let importers = importers(&project);
        let mut rng = Rng(11);
        let mut seen = BTreeSet::new();
        for _ in 0..200 {
            let file = ["A", "B", "C", "D"][rng.below(4)];
            if let Some(edit) = choose(&project, &importers, file, true, 1, &mut rng) {
                if let Some(module) = edit.module() {
                    let all = dependents(&importers, module, usize::MAX);
                    assert!(all.len() <= 1, "{edit:?}");
                }
                assert_ne!(edit, Edit::Lakefile(Event::Options));
                seen.insert(edit.name(file, true));
            }
            if let Some(edit) = choose(&project, &importers, file, false, 1, &mut rng) {
                assert_ne!(edit, Edit::Lakefile(Event::Lakefile));
                seen.insert(edit.name(file, false));
            }
        }
        for name in [
            "bounded body",
            "bounded import",
            "bounded lakefile",
            "bounded dependency",
            "unbounded body",
            "unbounded import",
            "unbounded options",
            "unbounded dependency",
        ] {
            assert!(seen.contains(name), "no {name} in {seen:?}");
        }
    }

    #[test]
    fn an_undo_gives_the_first_content() {
        let (_dir, mut project) = project();
        let content = project.content();
        let root = project.root.clone();
        let original = fs::read_to_string(root.join("D.lean")).unwrap();
        let lakefile = fs::read_to_string(root.join("lakefile.toml")).unwrap();
        for edit in [
            Edit::Body("D".to_owned()),
            Edit::Import("D".to_owned(), "C".to_owned()),
            Edit::Lakefile(Event::Options),
            Edit::Lakefile(Event::Lakefile),
        ] {
            project.apply(&edit).unwrap();
            assert_ne!(project.content(), content, "{edit:?}");
            project.undo(&edit).unwrap();
            assert_eq!(project.content(), content, "{edit:?}");
        }
        assert_eq!(fs::read_to_string(root.join("D.lean")).unwrap(), original);
        assert_eq!(
            fs::read_to_string(root.join("lakefile.toml")).unwrap(),
            lakefile
        );
        // An import edit is in the imports while it lasts.
        project
            .apply(&Edit::Import("D".to_owned(), "C".to_owned()))
            .unwrap();
        assert_eq!(project.dependencies("D"), ["A", "B", "C"]);
    }
}
