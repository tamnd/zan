//! The plan: the targets that `lake build` gets, and what Lake does with
//! each module.

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{Value, json};
use zan_imports::Name;
use zan_trace::{
    Action, Compile, Epoch, IndexConfig, IndexStats, IndexWrite, Library, Link, Make, Report,
    Restore, StaticLib, Target, Unknown, trace_native, trace_workspace, trace_workspace_later,
    trace_workspace_timed, trace_workspace_with,
};

use crate::Error;
use crate::config::{Loaded, spec_name};
use crate::needs::{Rest, default_links, default_statics, default_target, static_lib};

/// The number of modules of a list that the text shows.
const TEXT_LIMIT: usize = 50;

/// One module of a list of the plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// The module name, with escapes, as Lake writes it in its output.
    pub module: Name,
    /// The package of the module, if exactly one package has it.
    pub package: Option<Name>,
    /// Why the module is in the list.
    pub reason: String,
    /// For an unknown module: the kind of the reason, such as `import`.
    pub kind: Option<&'static str>,
    /// For a restored module: the verb of the job line that Lake prints
    /// (`Replayed`, `Reused` or `Unpacked`), from the rules of
    /// [`zan_trace::Shown`].
    pub job: Option<&'static str>,
}

/// A file that Lake makes from the `.c` files of modules.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct File {
    /// The module, the library or the executable with the facet, such as
    /// `A.B:c.o.export`, `A:static` or `tool:exe`.
    pub target: String,
    /// The package.
    pub package: Name,
    /// The path.
    pub file: PathBuf,
    /// What Lake does with it.
    pub make: Make,
    /// For an object file: how Lake compiles it, if zan knows it.
    pub compile: Option<Compile>,
    /// For a static library or an executable: which one it is.
    pub link: Option<Link>,
    /// For a static library or an executable: the object files that Lake
    /// links, as indices in [`Plan::objects`].
    pub objects: Vec<usize>,
}

/// What `lake build` does with the modules of its targets and of their
/// imports. The lists are never mixed: each module is in exactly one.
#[derive(Debug, Clone, Default)]
pub struct Plan {
    /// The tag of the toolchain.
    pub tag: String,
    /// The commit in the traces.
    pub githash: String,
    /// Lake builds these modules.
    pub builds: Vec<Entry>,
    /// Lake restores these modules from an `.ltar` archive or from its
    /// artifact cache, and does not build them.
    pub restores: Vec<Entry>,
    /// Lake builds these modules only if an import gets other artifacts.
    pub may_build: Vec<Entry>,
    /// zan computes a custom target whose hash does not give the saved
    /// trace of these modules. A file of the target changed, or zan
    /// computes the hash wrongly. Lake builds these modules if a file
    /// changed.
    pub mismatch: Vec<Entry>,
    /// zan does not know what Lake does with these modules.
    pub unknown: Vec<Entry>,
    /// These modules are up to date.
    pub up_to_date: Vec<Name>,
    /// The object files that the static libraries and the executables of
    /// the targets need.
    pub objects: Vec<File>,
    /// The static libraries and the executables of the targets.
    pub links: Vec<File>,
    /// The parts of the targets that zan does not plan, such as the link
    /// of a shared library.
    pub not_planned: Vec<String>,
    /// The packages whose modules need a part in `not_planned`: Lake runs
    /// a target of `needs` that zan does not plan, or the job of a custom
    /// target (npm), before it builds them. zan does not check that part
    /// against a saved trace, so it only half knows the modules of these
    /// packages that build.
    pub half_planned: Vec<Name>,
}

impl Plan {
    /// Whether the plan says what Lake does with each module and each
    /// object file of the targets: no module has a mismatch, no module and
    /// no object file is unknown, and zan plans each target.
    pub fn is_exact(&self) -> bool {
        self.mismatch.is_empty()
            && self.unknown.is_empty()
            && self.not_planned.is_empty()
            && self.unknown_objects() == 0
    }

    /// Whether Lake has nothing to do for the targets: the plan is exact,
    /// and all its modules and files are up to date. For a plan with no
    /// modules this is false.
    pub fn is_up_to_date(&self) -> bool {
        let mut files = self.objects.iter().chain(&self.links);
        self.is_exact()
            && self.half_planned.is_empty()
            && !self.is_empty()
            && self.len() == self.up_to_date.len()
            && files.all(|f| f.make == Make::UpToDate)
    }

    fn unknown_objects(&self) -> usize {
        let unknown = |o: &&File| matches!(o.make, Make::Unknown(_));
        self.objects.iter().filter(unknown).count()
    }

    /// The number of modules in the plan.
    pub fn len(&self) -> usize {
        self.builds.len()
            + self.restores.len()
            + self.may_build.len()
            + self.mismatch.len()
            + self.unknown.len()
            + self.up_to_date.len()
    }

    /// Whether the plan has no modules.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Why the plan is not exact, or `None` if it is.
    pub fn why_not_exact(&self) -> Option<String> {
        let mut why = Vec::new();
        if !self.mismatch.is_empty() {
            why.push(format!("{} modules have a mismatch", self.mismatch.len()));
        }
        if !self.unknown.is_empty() {
            // The kinds of the reasons. A module of kind `import` is
            // unknown only because an import is.
            let mut kinds = std::collections::BTreeMap::new();
            for e in &self.unknown {
                *kinds.entry(e.kind.unwrap_or("other")).or_insert(0usize) += 1;
            }
            let kinds: Vec<String> = kinds.iter().map(|(k, n)| format!("{n} {k}")).collect();
            why.push(format!(
                "{} modules are unknown ({})",
                self.unknown.len(),
                kinds.join(", ")
            ));
        }
        let objects = self.unknown_objects();
        if objects > 0 {
            why.push(format!("{objects} object files are unknown"));
        }
        if !self.not_planned.is_empty() {
            why.push(format!(
                "zan does not plan {} parts of the targets",
                self.not_planned.len()
            ));
        }
        (!why.is_empty()).then(|| why.join(" and "))
    }

    /// The plan as text, for a terminal.
    pub fn to_text(&self) -> String {
        let mut s = String::new();
        let _ = writeln!(
            s,
            "toolchain {} ({}), {} modules",
            self.tag,
            self.githash,
            self.len()
        );
        for (n, what) in [
            (self.builds.len(), "build"),
            (self.restores.len(), "restore"),
            (self.may_build.len(), "may build"),
            (self.mismatch.len(), "mismatch"),
            (self.unknown.len(), "unknown"),
            (self.up_to_date.len(), "up to date"),
        ] {
            let _ = writeln!(s, "{n:>8}  {what}");
        }
        for (what, files) in [("objects", &self.objects), ("links", &self.links)] {
            if !files.is_empty() {
                let _ = writeln!(s, "{what}: {} ({})", files.len(), counts(what, files));
            }
        }
        match self.why_not_exact() {
            None => s.push_str("The plan is exact.\n"),
            Some(why) => {
                let _ = writeln!(s, "The plan is not exact: {why}. Lake decides for these.");
            }
        }
        for (what, list) in [
            ("build", &self.builds),
            ("restore", &self.restores),
            ("may build", &self.may_build),
            ("mismatch", &self.mismatch),
            ("unknown", &self.unknown),
        ] {
            // The modules that are unknown for their own reason come first:
            // they are the causes.
            let mut list: Vec<&Entry> = list.iter().collect();
            list.sort_by_key(|e| e.kind == Some("import"));
            for e in list.iter().take(TEXT_LIMIT) {
                let _ = writeln!(s, "{what}: {}: {}", e.module, e.reason);
            }
            if list.len() > TEXT_LIMIT {
                let _ = writeln!(
                    s,
                    "{what}: and {} more (see --json)",
                    list.len() - TEXT_LIMIT
                );
            }
        }
        for f in &self.links {
            let _ = match &f.make {
                // An unknown link is in the last list.
                Make::UpToDate | Make::Unknown(_) => Ok(()),
                Make::Restores => writeln!(s, "restore: {}: from its artifact cache", f.target),
                Make::Makes(why) => writeln!(s, "link: {}: {why}", f.target),
                Make::MayMake(why) => writeln!(s, "may link: {}: {why}", f.target),
            };
        }
        for what in &self.not_planned {
            let _ = writeln!(s, "not planned: {what}");
        }
        s
    }

    /// The plan as one JSON object.
    pub fn to_json(&self) -> Value {
        let list = |l: &[Entry]| -> Vec<Value> {
            l.iter()
                .map(|e| {
                    let mut v = json!({
                        "module": e.module.to_string(),
                        "package": e.package.as_ref().map(ToString::to_string),
                        "reason": e.reason,
                    });
                    if let Some(map) = v.as_object_mut() {
                        if let Some(kind) = e.kind {
                            map.insert("kind".to_owned(), kind.into());
                        }
                        if let Some(job) = e.job {
                            map.insert("job".to_owned(), job.to_lowercase().into());
                        }
                    }
                    v
                })
                .collect()
        };
        let files = |l: &[File]| l.iter().map(File::to_json).collect::<Vec<_>>();
        json!({
            "tag": self.tag,
            "githash": self.githash,
            "exact": self.is_exact(),
            "why_not_exact": self.why_not_exact(),
            "counts": {
                "builds": self.builds.len(),
                "restores": self.restores.len(),
                "may_build": self.may_build.len(),
                "mismatch": self.mismatch.len(),
                "unknown": self.unknown.len(),
                "up_to_date": self.up_to_date.len(),
                "objects": self.objects.len(),
                "links": self.links.len(),
            },
            "builds": list(&self.builds),
            "restores": list(&self.restores),
            "may_build": list(&self.may_build),
            "mismatch": list(&self.mismatch),
            "unknown": list(&self.unknown),
            "up_to_date": self.up_to_date.iter().map(ToString::to_string).collect::<Vec<_>>(),
            "objects": files(&self.objects),
            "links": files(&self.links),
            "not_planned": self.not_planned,
        })
    }
}

impl File {
    fn to_json(&self) -> Value {
        let (action, reason) = match &self.make {
            Make::UpToDate => ("up-to-date", None),
            Make::Restores => ("restores", None),
            Make::Makes(why) => ("builds", Some(why)),
            Make::MayMake(why) => ("may-build", Some(why)),
            Make::Unknown(why) => ("unknown", Some(why)),
        };
        json!({
            "target": self.target,
            "package": self.package.to_string(),
            "file": self.file.display().to_string(),
            "action": action,
            "reason": reason,
        })
    }
}

/// How many files Lake makes, may make and so on, as text. `what` is
/// `objects` or `links`.
fn counts(what: &str, files: &[File]) -> String {
    let (make, may) = if what == "objects" {
        ("compile", "may compile")
    } else {
        ("link", "may link")
    };
    let count = |is: fn(&Make) -> bool| files.iter().filter(|f| is(&f.make)).count();
    let kinds = [
        (make, count(|m| matches!(m, Make::Makes(_)))),
        ("restore", count(|m| matches!(m, Make::Restores))),
        (may, count(|m| matches!(m, Make::MayMake(_)))),
        ("unknown", count(|m| matches!(m, Make::Unknown(_)))),
        ("up to date", count(|m| matches!(m, Make::UpToDate))),
    ];
    let kinds = kinds.iter().filter(|(_, n)| *n > 0);
    let kinds: Vec<String> = kinds.map(|(kind, n)| format!("{n} {kind}")).collect();
    kinds.join(", ")
}

/// The plan of `lake build SPECS` in the loaded workspace. With no specs,
/// Lake builds the default targets of the root package.
///
/// # Errors
///
/// A spec that names no target, as Lake fails for it.
pub fn plan(loaded: &mut Loaded, specs: &[String]) -> Result<Plan, Error> {
    plan_by(loaded, specs, trace_workspace).map(|(plan, _)| plan)
}

/// [`plan`], with the reports of the trace that the plan comes from, in
/// the order of [`zan_trace::trace_workspace`]. A caller that needs the
/// reports too, such as the build gate, does not trace the workspace again.
/// With `index`, the traces come from the trace index, as for [`plan_with`].
///
/// # Errors
///
/// A spec that names no target, as for [`plan`].
pub fn plan_with_reports(
    loaded: &mut Loaded,
    specs: &[String],
    index: Option<&IndexConfig>,
) -> Result<(Plan, Vec<Report>), Error> {
    plan_by(loaded, specs, |ws| match index {
        Some(config) => trace_workspace_with(ws, config).0,
        None => trace_workspace(ws),
    })
}

/// [`plan`], with the trace index of `config`: the traces of the modules
/// whose files did not change come from the index (see
/// [`zan_trace::trace_workspace_with`]). The plan is the same as the plan
/// of [`plan`].
///
/// # Errors
///
/// A spec that names no target, as for [`plan`].
pub fn plan_with(
    loaded: &mut Loaded,
    specs: &[String],
    config: &IndexConfig,
) -> Result<(Plan, IndexStats), Error> {
    let (plan, later) = plan_later(loaded, specs, config)?;
    Ok((plan, later.finish()))
}

/// [`plan_with`], with the writes of the index left to
/// [`IndexLater::finish`]: a caller can show the plan first.
///
/// # Errors
///
/// A spec that names no target, as for [`plan`].
pub fn plan_later<'c>(
    loaded: &mut Loaded,
    specs: &[String],
    config: &'c IndexConfig,
) -> Result<(Plan, IndexLater<'c>), Error> {
    let mut write = None;
    let (plan, reports) = plan_by(loaded, specs, |ws| {
        let (reports, w) = trace_workspace_later(ws, config);
        write = Some(w);
        reports
    })?;
    Ok((plan, IndexLater { write, reports }))
}

/// What [`plan_later`] leaves to do: write the trace index and keep the
/// answer of the run.
#[derive(Debug)]
pub struct IndexLater<'c> {
    write: Option<IndexWrite<'c>>,
    reports: Vec<Report>,
}

impl IndexLater<'_> {
    /// Write the new index and keep the answer, if zan may, and give what
    /// the index did. If zan cannot write, the stats say why, and nothing
    /// else changes.
    #[must_use]
    pub fn finish(self) -> IndexStats {
        if let Some(w) = self.write {
            w.finish(&self.reports)
        } else {
            IndexStats::default()
        }
    }
}

/// [`plan`], and the time that zan took to compute the modules (see
/// [`zan_trace::trace_workspace_timed`]).
///
/// # Errors
///
/// A spec that names no target, as for [`plan`].
pub fn plan_timed(loaded: &mut Loaded, specs: &[String]) -> Result<(Plan, Duration), Error> {
    let mut took = Duration::ZERO;
    let (plan, _) = plan_by(loaded, specs, |ws| {
        let (reports, t) = trace_workspace_timed(ws);
        took = t;
        reports
    })?;
    Ok((plan, took))
}

fn plan_by(
    loaded: &mut Loaded,
    specs: &[String],
    trace: impl FnOnce(&zan_trace::Workspace) -> Vec<Report>,
) -> Result<(Plan, Vec<Report>), Error> {
    let mut rest = Rest::default();
    let targets = select(loaded, specs, &mut rest)?;
    loaded.workspace.targets = Some(targets);
    let reports = trace(&loaded.workspace);
    let mut plan = sort(loaded, &reports);
    let needed = package_rest(loaded, &reports);
    rest.add(&needed.rest);
    native_rest(&loaded.workspace, &reports, &mut rest);
    let unknown = link(loaded, &reports, &mut rest, &mut plan);
    plan.half_planned = needed.half_planned(&unknown);
    plan.not_planned = rest.not_planned;
    Ok((plan, reports))
}

/// Plan the static libraries and the executables of `rest` and their object
/// files. One that is unknown also gets a line in `not_planned`. Gives the
/// unknown ones.
fn link(loaded: &Loaded, reports: &[Report], rest: &mut Rest, plan: &mut Plan) -> Vec<Link> {
    let mut unknown = Vec::new();
    let ws = &loaded.workspace;
    let native = trace_native(ws, reports, &rest.links);
    // Lake may download a build of the package first, with its files.
    let make = |p: usize, make: Make| match &loaded.targets[p].download {
        Some(why) if make != Make::UpToDate => Make::Unknown(why.clone()),
        _ => make,
    };
    for o in native.objects {
        let facet = if o.export {
            "c.o.export"
        } else {
            "c.o.noexport"
        };
        plan.objects.push(File {
            target: format!("{}:{facet}", o.module),
            package: ws.packages[o.package].name.clone(),
            file: o.file,
            make: make(o.package, o.make),
            compile: o.compile,
            link: None,
            objects: Vec::new(),
        });
    }
    for l in native.links {
        let (package, kind, target) = match l.wanted {
            Link::Static(StaticLib {
                package,
                library,
                export,
            }) => {
                let facet = if export { "static.export" } else { "static" };
                let name = &ws.packages[package].libs[library].name;
                (package, "static library", format!("{name}:{facet}"))
            }
            Link::Exe(package, e) => {
                let name = &ws.packages[package].exes[e].lib.name;
                (package, "executable", format!("{name}:exe"))
            }
        };
        let pkg = &ws.packages[package];
        let make = make(package, l.make);
        if let Make::Unknown(why) = &make {
            unknown.push(l.wanted);
            rest.line(format!("the {kind} {target} of {}: {why}", pkg.name));
        }
        plan.links.push(File {
            target,
            package: pkg.name.clone(),
            file: l.file,
            make,
            compile: None,
            link: Some(l.wanted),
            objects: l.objects,
        });
    }
    unknown
}

/// What the packages of the reports add to the plan.
#[derive(Debug, Default)]
struct Needed {
    /// What Lake builds besides the modules.
    rest: Rest,
    /// The packages with a library that needs a target or a job that zan
    /// does not plan.
    half: Vec<Name>,
    /// The static libraries and the executables that a library of a package
    /// needs.
    links: Vec<(Name, Link)>,
}

impl Needed {
    /// The packages that zan plans only in part, when the links `unknown`
    /// have no answer.
    fn half_planned(self, unknown: &[Link]) -> Vec<Name> {
        let links = self.links.into_iter();
        let links = links.filter(|(_, link)| unknown.contains(link));
        let mut half = self.half;
        half.extend(links.map(|(package, _)| package));
        let mut seen = HashSet::new();
        half.retain(|package| seen.insert(package.clone()));
        half
    }
}

/// What the packages of the reports add to the targets: a ProofWidgets
/// lakefile that zan does not know, what a library needs besides modules,
/// and a known custom target whose job Lake runs (npm).
fn package_rest(loaded: &Loaded, reports: &[Report]) -> Needed {
    let ws = &loaded.workspace;
    let epoch = Epoch::for_tag(&ws.tag);
    let mut out = Needed::default();
    for (p, pkg) in ws.packages.iter().enumerate() {
        let mine: Vec<&Report> = reports
            .iter()
            .filter(|r| r.package.as_ref() == Some(&pkg.name))
            .collect();
        if mine.is_empty() {
            continue;
        }
        for line in &loaded.targets[p].not_planned {
            out.rest.line(line.clone());
        }
        for (name, needs) in &loaded.targets[p].needs {
            if mine.iter().any(|r| r.library.as_ref() == Some(name)) {
                out.rest.add(needs);
                let links = needs.links.iter();
                out.links.extend(links.map(|l| (pkg.name.clone(), *l)));
                if !needs.not_planned.is_empty() {
                    out.half.push(pkg.name.clone());
                }
            }
        }
        let mut deps = Vec::new();
        for lib in &pkg.libs {
            if let Some(dep) = &lib.known_dep
                && !deps.contains(&dep)
                && mine.iter().any(|r| r.library.as_ref() == Some(&lib.name))
            {
                deps.push(dep);
            }
        }
        for dep in deps {
            if dep
                .job(epoch, pkg.cache_write)
                .is_ok_and(|job| !job.up_to_date)
            {
                out.rest.line(dep.not_planned());
                out.half.push(pkg.name.clone());
            }
        }
    }
    out
}

/// The shared libraries that Lake loads into a module that it builds, may
/// build or restores, and that zan does not plan: one line in `rest` for
/// each. Lake builds them before it reads the trace of the module
/// (`Module.recFetchSetup` and `Module.fetchImportLibs` in
/// `src/lake/Lake/Build/Module.lean`), also with `--no-build`.
///
/// When zan can compute the trace of such a module, the module is unknown
/// (see [`zan_trace::Unknown::NativeLibs`]). An import that may build stops
/// zan before that, so without these lines the plan would leave out the
/// object files of the shared libraries with no word.
fn native_rest(ws: &zan_trace::Workspace, reports: &[Report], rest: &mut Rest) {
    let mut all = ws
        .packages
        .iter()
        .flat_map(|p| p.libs.iter().chain(p.exes.iter().map(|e| &e.lib)));
    if !all.any(|l| l.precompile_imports || l.should_precompile || l.native_libs.is_some()) {
        return;
    }
    let lib_of = |r: &Report| {
        let pkg = ws
            .packages
            .iter()
            .find(|p| r.package.as_ref() == Some(&p.name))?;
        let name = r.library.as_ref()?;
        let mut libs = pkg.libs.iter().chain(pkg.exes.iter().map(|e| &e.lib));
        Some((pkg, libs.find(|l| &l.name == name)?))
    };
    let mut precompiled: Vec<(&zan_trace::Package, &zan_trace::Library)> = Vec::new();
    for (pkg, lib) in reports.iter().filter_map(lib_of) {
        if lib.should_precompile && !precompiled.iter().any(|(_, l)| std::ptr::eq(*l, lib)) {
            precompiled.push((pkg, lib));
        }
    }
    let runs = |r: &&Report| !matches!(r.action, Action::UpToDate | Action::Unknown(_));
    for (pkg, lib) in reports.iter().filter(runs).filter_map(lib_of) {
        if lib.precompile_imports {
            rest.line(format!(
                "the shared libraries that the modules of {} of {} load, as {} precompiles its imports",
                lib.name, pkg.name, lib.name
            ));
        }
        if let Some(what) = &lib.native_libs {
            rest.line(format!("{what} of {} of {}", lib.name, pkg.name));
        }
        // A module of another library loads a precompiled import with
        // its whole library.
        for (p, l) in precompiled.iter().filter(|(_, l)| !std::ptr::eq(*l, lib)) {
            rest.line(format!(
                "the shared library of {} of {}, which is precompiled, if a module of another library imports it",
                l.name, p.name
            ));
        }
    }
}

/// Put each module in its list.
fn sort(loaded: &Loaded, reports: &[Report]) -> Plan {
    let ws = &loaded.workspace;
    let index: HashMap<&Name, usize> = ws
        .packages
        .iter()
        .enumerate()
        .map(|(i, p)| (&p.name, i))
        .collect();
    let mut plan = Plan {
        tag: ws.tag.clone(),
        githash: ws.toolchain.githash.clone(),
        ..Plan::default()
    };
    for r in reports {
        let entry = |reason: String, kind: Option<&'static str>| Entry {
            module: r.module.clone(),
            package: r.package.clone(),
            reason,
            kind,
            job: None,
        };
        // Lake checks out a package before it downloads a build of it, so
        // that reason comes first.
        let checkout = matches!(r.action, Action::Unknown(Unknown::Checkout(_)));
        let download = r
            .package
            .as_ref()
            .filter(|_| !checkout)
            .and_then(|p| index.get(p))
            .and_then(|&p| loaded.targets[p].download.as_deref());
        match (&r.action, download) {
            (Action::UpToDate, _) => plan.up_to_date.push(r.module.clone()),
            (_, Some(why)) => plan.unknown.push(entry(why.to_owned(), Some("download"))),
            (Action::Builds(why), None) => plan.builds.push(entry(why.clone(), None)),
            (Action::Restores(restore), None) => {
                let reason = match restore {
                    Restore::Archive(p, _) => format!("Lake unpacks {}", p.display()),
                    Restore::Cache(p, _) => {
                        format!("Lake restores it from its artifact cache ({})", p.display())
                    }
                };
                plan.restores.push(Entry {
                    job: Some(restore.shown().as_str()),
                    ..entry(reason, None)
                });
            }
            (Action::MayBuild(names), None) => {
                let names: Vec<String> = names.iter().map(ToString::to_string).collect();
                let why = format!("if an import gets other artifacts: {}", names.join(", "));
                plan.may_build.push(entry(why, None));
            }
            (Action::Mismatch(why), None) => plan.mismatch.push(entry(why.clone(), None)),
            (Action::Unknown(why), None) => plan.unknown.push(Entry {
                kind: Some(why.kind()),
                ..entry(why.to_string(), None)
            }),
        }
    }
    plan
}

/// The targets of `lake build SPECS`, as `parseTargetSpecs` in
/// `src/lake/Lake/CLI/Build.lean` resolves them.
fn select(loaded: &Loaded, specs: &[String], rest: &mut Rest) -> Result<Vec<Target>, Error> {
    let mut targets = Vec::new();
    let mut add = |found: Vec<Target>| {
        for t in found {
            if !targets.contains(&t) {
                targets.push(t);
            }
        }
    };
    for spec in specs {
        add(resolve(loaded, spec, rest)?);
    }
    if specs.is_empty() {
        add(package_defaults(loaded, 0, rest)?);
    }
    Ok(targets)
}

/// One spec: `[@]TARGET[:FACET]`, `[@]PKG/TARGET`, `+MODULE` or
/// `PKG/+MODULE`.
fn resolve(loaded: &Loaded, spec: &str, rest: &mut Rest) -> Result<Vec<Target>, Error> {
    let (base, facet) = match spec.split(':').collect::<Vec<_>>().as_slice() {
        [base] => (*base, None),
        [base, facet] => (*base, Some(*facet)),
        _ => {
            return Err(Error::new(format!(
                "the target `{spec}` has more than one `:`"
            )));
        }
    };
    if let Some(facet) = facet.filter(|f| !f.is_empty()) {
        if let Some((p, name)) = target_of(loaded, base) {
            let pkg = &loaded.workspace.packages[p];
            if let Some(l) = pkg.libs.iter().position(|l| l.name == name)
                && let Some(link) = static_lib(facet, (p, l))
            {
                rest.link(link);
                return Ok(vec![Target::Library(p, l)]);
            }
            if facet == "exe"
                && let Some(e) = pkg.exes.iter().position(|e| e.lib.name == name)
            {
                return Ok(exe_target(loaded, (p, e), rest));
            }
        }
        rest.line(format!("the facet `{facet}` of `{spec}`"));
        return Ok(Vec::new());
    }
    if Path::new(base).extension().is_some_and(|ext| ext == "lean") {
        rest.line(format!("the file target `{spec}`"));
        return Ok(Vec::new());
    }
    let (explicit, base) = match base.strip_prefix('@') {
        Some(rest) => (true, rest),
        None => (false, base),
    };
    if let Some(module) = base.strip_prefix('+').filter(|_| !explicit) {
        return module_target(loaded, None, module);
    }
    match base.split('/').collect::<Vec<_>>().as_slice() {
        [""] => package_defaults(loaded, 0, rest),
        [one] if explicit => package_defaults(loaded, package(loaded, one)?, rest),
        [one] => in_workspace(loaded, &spec_name(one), rest),
        [pkg, ""] => package_defaults(loaded, package(loaded, pkg)?, rest),
        [pkg, target] => {
            let p = package(loaded, pkg)?;
            match target.strip_prefix('+') {
                Some(module) => module_target(loaded, Some(p), module),
                None => in_package(loaded, p, &spec_name(target), rest),
            }
        }
        _ => Err(Error::new(format!(
            "the target `{spec}` has more than one `/`"
        ))),
    }
}

/// The package and the name of the target that `TARGET` or `[@]PKG/TARGET`
/// names, if it names one.
fn target_of(loaded: &Loaded, base: &str) -> Option<(usize, Name)> {
    let packages = &loaded.workspace.packages;
    let (packages, name) = match base.split_once('/') {
        Some((pkg, target)) => {
            let p = package(loaded, pkg.strip_prefix('@').unwrap_or(pkg)).ok()?;
            (p..p + 1, spec_name(target))
        }
        None => (0..packages.len(), spec_name(base)),
    };
    // The first package with a target of the name has it.
    let p = { packages }.find(|&p| has_target(loaded, p, &name))?;
    Some((p, name))
}

fn has_target(loaded: &Loaded, p: usize, name: &Name) -> bool {
    let pkg = &loaded.workspace.packages[p];
    let mut others = loaded.targets[p].others.iter();
    pkg.libs.iter().any(|l| &l.name == name)
        || pkg.exes.iter().any(|e| &e.lib.name == name)
        || others.any(|(other, _)| other == name)
}

/// The package named `text`; empty is the root.
fn package(loaded: &Loaded, text: &str) -> Result<usize, Error> {
    if text.is_empty() {
        return Ok(0);
    }
    let name = spec_name(text);
    loaded
        .workspace
        .packages
        .iter()
        .position(|p| p.name == name)
        .ok_or_else(|| Error::new(format!("unknown package `{text}`")))
}

/// `+MODULE`: a module of the package, or of any package.
fn module_target(loaded: &Loaded, pkg: Option<usize>, text: &str) -> Result<Vec<Target>, Error> {
    let name = Name::parse(text);
    if has_module(loaded, pkg, &name) {
        Ok(vec![Target::Module(name)])
    } else {
        Err(Error::new(format!("unknown module `{text}`")))
    }
}

pub(crate) fn has_module(loaded: &Loaded, pkg: Option<usize>, name: &Name) -> bool {
    let packages = &loaded.workspace.packages;
    let mut libs = packages
        .iter()
        .enumerate()
        .filter(|(p, _)| pkg.is_none_or(|only| only == *p))
        .flat_map(|(_, p)| &p.libs);
    libs.any(|l| l.is_buildable(name))
}

/// `resolveDefaultPackageTarget`.
fn package_defaults(loaded: &Loaded, p: usize, rest: &mut Rest) -> Result<Vec<Target>, Error> {
    let mut out = Vec::new();
    for name in &loaded.targets[p].defaults {
        out.extend(in_package(loaded, p, name, rest)?);
    }
    Ok(out)
}

/// `resolveTargetInPackage`: a target of the package, else a module of it.
fn in_package(
    loaded: &Loaded,
    p: usize,
    name: &Name,
    rest: &mut Rest,
) -> Result<Vec<Target>, Error> {
    if let Some(found) = decl(loaded, p, name, rest) {
        return Ok(found);
    }
    if has_module(loaded, Some(p), name) {
        return Ok(vec![Target::Module(name.clone())]);
    }
    let pkg = &loaded.workspace.packages[p].name;
    Err(Error::new(format!(
        "the package {pkg} has no target `{name}`"
    )))
}

/// `resolveTargetInWorkspace`: a target of a package, else a package,
/// else a module.
fn in_workspace(loaded: &Loaded, name: &Name, rest: &mut Rest) -> Result<Vec<Target>, Error> {
    for p in 0..loaded.workspace.packages.len() {
        if let Some(found) = decl(loaded, p, name, rest) {
            return Ok(found);
        }
    }
    if let Some(p) = loaded
        .workspace
        .packages
        .iter()
        .position(|p| &p.name == name)
    {
        return package_defaults(loaded, p, rest);
    }
    if has_module(loaded, None, name) {
        return Ok(vec![Target::Module(name.clone())]);
    }
    Err(Error::new(format!("unknown target `{name}`")))
}

/// The root module of the executable `e` of the package `p`. Lake builds
/// it with the library of the executable (`LeanExe.root` and
/// `LeanExeConfig.toLeanLibConfig` in `Config/LeanExe.lean`). If a library
/// has it too, an import finds that library, and Lake builds the module
/// once: zan plans it only if the library is in the same package and
/// builds it the same.
fn exe_root(loaded: &Loaded, p: usize, e: usize, rest: &mut Rest) -> Vec<Target> {
    let packages = &loaded.workspace.packages;
    let exe = &packages[p].exes[e];
    let owners: Vec<(usize, &Library)> = packages
        .iter()
        .enumerate()
        .filter_map(|(q, pkg)| {
            let lib = pkg.libs.iter().rfind(|l| l.is_buildable(&exe.root))?;
            Some((q, lib))
        })
        .collect();
    match owners.as_slice() {
        [] => vec![Target::Executable(p, e)],
        [(q, lib)] if *q == p && lib.builds_like(&exe.lib) => {
            vec![Target::Module(exe.root.clone())]
        }
        [(q, lib), ..] => {
            rest.line(format!(
                "the root module {} of the executable {}: the library {} of {} has it too, \
                 with other settings or in another package",
                exe.root, exe.lib.name, lib.name, packages[*q].name
            ));
            Vec::new()
        }
    }
}

/// The root module and the link of the executable `e` of the package `p`.
/// An executable whose root zan does not plan has only the line that
/// [`exe_root`] gives.
pub(crate) fn exe_target(loaded: &Loaded, (p, e): (usize, usize), rest: &mut Rest) -> Vec<Target> {
    let root = exe_root(loaded, p, e, rest);
    if !root.is_empty() {
        rest.link(Link::Exe(p, e));
    }
    root
}

/// The target declaration `name` of the package `p`, if there is one.
fn decl(loaded: &Loaded, p: usize, name: &Name, rest: &mut Rest) -> Option<Vec<Target>> {
    let pkg = &loaded.workspace.packages[p];
    if let Some(l) = pkg.libs.iter().position(|l| &l.name == name) {
        let raw = &loaded.targets[p].libs[l];
        for link in default_statics(raw, (p, l)) {
            rest.link(link);
        }
        if let Some(facets) = default_links(raw) {
            rest.line(format!(
                "the default facet {facets} of the library {name}; zan plans only the modules"
            ));
        }
        return Some(vec![default_target(raw, (p, l))]);
    }
    if let Some(e) = pkg.exes.iter().position(|exe| &exe.lib.name == name) {
        return Some(exe_target(loaded, (p, e), rest));
    }
    let targets = &loaded.targets[p];
    let (_, kind) = targets.others.iter().find(|(other, _)| other == name)?;
    rest.line(format!("the {kind} target {name} of {}", pkg.name));
    Some(Vec::new())
}

#[cfg(test)]
mod tests {
    use zan_trace::Class;

    use super::*;

    /// A report of a module that Lake builds.
    fn builds(module: &str, package: &str, library: &str) -> Report {
        Report {
            module: Name::parse(module),
            package: Some(Name::parse(package)),
            library: Some(Name::parse(library)),
            trace: None,
            class: Class::SameDepHash,
            action: Action::Builds("a reason".to_owned()),
            shows_log: false,
            warnings: Vec::new(),
        }
    }

    /// The package of a library that needs a target that zan does not plan
    /// is half planned. A package with a big rebuild next to it is not.
    #[test]
    fn a_need_that_zan_does_not_plan_makes_its_package_half_planned() {
        let loaded = crate::config::loaded(&[
            ("app", r#""lean_libs": [{"name": "App"}]"#),
            (
                "widgets",
                r#""lean_libs": [{"name": "W", "needs": ["gen"]}],
                "custom_targets": [{"name": "gen", "kind": "custom"}]"#,
            ),
            ("mathlib", r#""lean_libs": [{"name": "Mathlib"}]"#),
        ]);
        let mut reports = vec![builds("W.Basic", "widgets", "W")];
        reports.extend((0..500).map(|i| builds(&format!("Mathlib.M{i}"), "mathlib", "Mathlib")));
        let needed = package_rest(&loaded, &reports);
        assert_eq!(
            needed.rest.not_planned,
            ["the target gen that W of widgets needs: a target of the kind custom"]
        );
        assert_eq!(needed.half_planned(&[]), [Name::parse("widgets")]);
        // With no module of the library in the plan, the need is not part
        // of it.
        let needed = package_rest(&loaded, &reports[1..]);
        assert_eq!(needed.rest, Rest::default());
        assert_eq!(needed.half_planned(&[]), Vec::<Name>::new());
    }

    /// Lake builds the shared libraries that a module loads before it reads
    /// the trace of the module, also with `--no-build`. So a module that may
    /// build, builds or restores gets a line in `not_planned` for them. An
    /// unknown module or one that is up to date gets none.
    #[test]
    fn the_shared_libraries_that_a_module_loads_are_not_planned() {
        let mut loaded = crate::config::loaded(&[(
            "app",
            r#""lean_libs": [{"name": "Loose", "precompileModules": true},
                {"name": "Pre", "precompileLibrary": true},
                {"name": "Dyn", "dynlibs": ["d"]}, {"name": "App"}]"#,
        )]);
        let with = |module: &str, library: &str, action: Action| Report {
            action,
            ..builds(module, "app", library)
        };
        let lines = |loaded: &Loaded, reports: &[Report]| {
            let mut rest = Rest::default();
            native_rest(&loaded.workspace, reports, &mut rest);
            rest.not_planned
        };
        let may = || Action::MayBuild(vec![Name::parse("Dep.Tool")]);
        let loose = "the shared libraries that the modules of Loose of app load, \
                     as Loose precompiles its imports";
        let pre = "the shared library of Pre of app, which is precompiled, \
                   if a module of another library imports it";
        let native = || Action::Unknown(zan_trace::Unknown::NativeLibs(String::new()));
        assert_eq!(lines(&loaded, &[with("Loose.A", "Loose", may())]), [loose]);
        assert_eq!(
            lines(&loaded, &[with("Loose.A", "Loose", native())]),
            Vec::<String>::new()
        );
        let reports = [
            with("Pre.A", "Pre", Action::UpToDate),
            with("App", "App", may()),
        ];
        assert_eq!(lines(&loaded, &reports), [pre]);
        assert_eq!(lines(&loaded, &reports[..1]), Vec::<String>::new());
        let reports = [with("Pre.A", "Pre", may())];
        assert_eq!(lines(&loaded, &reports), Vec::<String>::new());
        let reports = [with("Dyn.A", "Dyn", Action::Builds(String::new()))];
        assert_eq!(
            lines(&loaded, &reports),
            ["the dynlibs and plugins d of Dyn of app"]
        );

        // The plan of the library `Loose` is then not exact.
        let reports = vec![with("Loose.A", "Loose", may())];
        let trace = |_: &zan_trace::Workspace| reports;
        let plan = plan_by(&mut loaded, &["Loose".to_owned()], trace)
            .unwrap()
            .0;
        assert_eq!(plan.not_planned, [loose]);
        assert!(!plan.is_exact());
    }

    /// The plan of the library `A`, which needs the static library of `B`,
    /// a library with `objs` entries in `moreLinkObjs`.
    fn static_need(objs: u8) -> Plan {
        let app = format!(
            r#""lean_libs": [{{"name": "A", "needs": ["B:static"]}}, {{"name": "B"}}],
            "lib_natives": [{{
                "name": "B", "lib_name": "B", "backend": "default", "leanc_args": [],
                "facets": ["module.o"], "facets_export": ["module.o"], "link_objs": {objs},
                "link_libs": 0
            }}]"#
        );
        let mut loaded = crate::config::loaded(&[("app", &app)]);
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("B.lean"), "").unwrap();
        let ws = &mut loaded.workspace;
        ws.platform_target = Some("x86_64-unknown-linux-gnu".to_owned());
        ws.packages[0].libs[1].src_dir = dir.path().to_owned();
        let reports = vec![builds("A", "app", "A"), builds("B", "app", "B")];
        let trace = |_: &zan_trace::Workspace| reports;
        plan_by(&mut loaded, &["A".to_owned()], trace).unwrap().0
    }

    #[test]
    fn a_static_library_that_zan_plans_does_not_make_its_package_half_planned() {
        let plan = static_need(0);
        assert!(
            matches!(plan.links[0].make, Make::Makes(_)),
            "{:?}",
            plan.links
        );
        assert_eq!(plan.not_planned, Vec::<String>::new());
        assert_eq!(plan.half_planned, Vec::<Name>::new());
    }

    #[test]
    fn a_static_library_with_no_answer_makes_its_package_half_planned() {
        let plan = static_need(1);
        assert!(
            matches!(plan.links[0].make, Make::Unknown(_)),
            "{:?}",
            plan.links
        );
        assert_eq!(plan.not_planned.len(), 1, "{:?}", plan.not_planned);
        assert_eq!(plan.half_planned, [Name::parse("app")]);
    }

    /// Lake's `translate-config` leaves out `nativeFacets` with no message.
    /// So zan has no answer for a file that a partial package makes from C
    /// code, also if the output has `lib_natives` and `exe_natives`. The
    /// library `C` has no modules, so no object file makes it unknown.
    #[test]
    fn a_partial_output_has_no_answer_for_native_targets() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("B.lean"), "").unwrap();
        std::fs::write(dir.path().join("Tool.lean"), "import B\n").unwrap();
        let plan = |fields: &str| {
            let native = |name: &str| {
                format!(
                    r#"{{"name": "{name}", "lib_name": "{name}", "backend": "default",
                    "leanc_args": [], "facets": ["module.o"], "facets_export": ["module.o"],
                    "link_objs": 0, "link_libs": 0, "link_args": []}}"#
                )
            };
            let app = format!(
                r#"{fields},
                "lean_libs": [{{"name": "B"}}, {{"name": "C", "roots": []}}],
                "lean_exes": [{{"name": "tool", "root": "Tool"}}],
                "lib_natives": [{}, {}], "exe_natives": [{}]"#,
                native("B"),
                native("C"),
                native("tool")
            );
            let mut loaded = crate::config::loaded(&[("app", &app)]);
            let ws = &mut loaded.workspace;
            ws.platform_target = Some("x86_64-unknown-linux-gnu".to_owned());
            let pkg = &mut ws.packages[0];
            let exes = pkg.exes.iter_mut().map(|e| &mut e.lib);
            for lib in pkg.libs.iter_mut().chain(exes) {
                lib.src_dir = dir.path().to_owned();
            }
            let specs = ["B:static", "B:static.export", "C:static", "C:static.export"];
            let specs = specs.into_iter().chain(["B:shared", "tool", "+B:c.o"]);
            let specs: Vec<String> = specs.map(str::to_owned).collect();
            let reports = vec![builds("B", "app", "B"), builds("Tool", "app", "tool")];
            let trace = |_: &zan_trace::Workspace| reports;
            plan_by(&mut loaded, &specs, trace).unwrap().0
        };
        // The shared library and the facet of the module.
        let full = plan(r#""partial": false"#);
        assert_eq!(full.links.len(), 5);
        assert!(full.links.iter().all(|l| matches!(l.make, Make::Makes(_))));
        assert_eq!(full.not_planned.len(), 2, "{:?}", full.not_planned);

        // Lake makes each file, because none is there. But a facet that the
        // output leaves out can replace the one that makes the file.
        // zan cannot read the `lakefile.lean` of this test, so it may
        // declare a facet.
        for (fields, hidden) in [
            (r#""partial": true"#, "so it may declare facets"),
            (
                r#""custom_targets": null"#,
                "the probe output does not list the custom targets",
            ),
        ] {
            let partial = plan(fields);
            assert_eq!(partial.links.len(), 5);
            for file in partial.links.iter().chain(&partial.objects) {
                assert!(
                    matches!(&file.make, Make::Unknown(why) if why.contains(hidden)),
                    "{file:?}"
                );
            }
            assert!(!partial.is_exact());
        }
        let partial = plan(r#""partial": true"#);
        assert_eq!(partial.not_planned.len(), 7, "{:?}", partial.not_planned);
    }

    /// A lakefile can replace a facet of Lake that makes object files,
    /// static libraries or executables, such as `lean_lib.static`,
    /// `module.c.o` or `lean_exe.exe` (see facets.rs). Then zan has no
    /// answer for these files, also when the file is not there, and also
    /// for the library `C`, which has no modules.
    #[test]
    fn a_replaced_facet_of_lake_leaves_no_answer_for_native_files() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("B.lean"), "").unwrap();
        std::fs::write(dir.path().join("Tool.lean"), "import B\n").unwrap();
        let plan = |facet: &str| {
            let native = |name: &str| {
                format!(
                    r#"{{"name": "{name}", "lib_name": "{name}", "backend": "default",
                    "leanc_args": [], "facets": ["module.o"], "facets_export": ["module.o"],
                    "link_objs": 0, "link_libs": 0, "link_args": []}}"#
                )
            };
            let app = format!(
                r#""facets": [{{"name": "{facet}", "on": "lean_lib"}}],
                "lean_libs": [{{"name": "B"}}, {{"name": "C", "roots": []}}],
                "lean_exes": [{{"name": "tool", "root": "Tool"}}],
                "lib_natives": [{}, {}], "exe_natives": [{}]"#,
                native("B"),
                native("C"),
                native("tool")
            );
            let mut loaded = crate::config::loaded(&[("app", &app)]);
            let ws = &mut loaded.workspace;
            ws.platform_target = Some("x86_64-unknown-linux-gnu".to_owned());
            let pkg = &mut ws.packages[0];
            let exes = pkg.exes.iter_mut().map(|e| &mut e.lib);
            for lib in pkg.libs.iter_mut().chain(exes) {
                lib.src_dir = dir.path().to_owned();
            }
            let specs = ["B:static", "C:static", "tool"].map(str::to_owned);
            let reports = vec![builds("B", "app", "B"), builds("Tool", "app", "tool")];
            let trace = |_: &zan_trace::Workspace| reports;
            plan_by(&mut loaded, &specs, trace).unwrap().0
        };
        // A facet of its own: no file is there, so Lake makes each one.
        let own = plan("lean_lib.mine");
        assert_eq!(own.links.len(), 3);
        assert!(
            own.links.iter().all(|l| matches!(l.make, Make::Makes(_))),
            "{:?}",
            own.links
        );
        for facet in ["lean_lib.static", "module.c.o", "lean_exe.exe"] {
            let replaced = plan(facet);
            assert_eq!(replaced.links.len(), 3, "{facet}");
            for file in replaced.links.iter().chain(&replaced.objects) {
                assert!(
                    matches!(&file.make, Make::Unknown(why) if why.contains("which replaces the facet")),
                    "{facet}: {file:?}"
                );
            }
            assert!(!replaced.is_exact(), "{facet}");
        }
    }

    /// Each way to name the executable `tool` gives its root and its link.
    #[test]
    fn a_spec_names_the_link_of_an_executable() {
        let loaded = crate::config::loaded(&[
            (
                "app",
                r#""lean_libs": [{"name": "A"}], "default_targets": ["tool"],
                "lean_exes": [{"name": "tool", "root": "Main"}, {"name": "again", "root": "D"}]"#,
            ),
            (
                "dep",
                r#""lean_libs": [{"name": "D"}], "lean_exes": [{"name": "far", "root": "D"}]"#,
            ),
        ]);
        let select = |specs: &[&str]| {
            let specs: Vec<String> = specs.iter().map(|s| (*s).to_owned()).collect();
            let mut rest = Rest::default();
            let targets = select(&loaded, &specs, &mut rest).unwrap();
            (targets, rest.links, rest.not_planned)
        };
        let tool = || {
            (
                vec![Target::Executable(0, 0)],
                vec![Link::Exe(0, 0)],
                vec![],
            )
        };
        for spec in ["tool", "tool:exe", "app/tool", "@app/tool:exe", "/tool"] {
            assert_eq!(select(&[spec]), tool(), "{spec}");
        }
        assert_eq!(select(&[]), tool());
        let far = vec![Target::Module(Name::parse("D"))];
        assert_eq!(select(&["far:exe"]), (far, vec![Link::Exe(1, 0)], vec![]));
        // The root is a module of another package too.
        let (roots, exes, notes) = select(&["again:exe"]);
        assert_eq!((roots, exes, notes.len()), (vec![], vec![], 1));
        for spec in ["A:exe", "tool:static", "tool:docs"] {
            let line = format!(
                "the facet `{}` of `{spec}`",
                spec.split_once(':').unwrap().1
            );
            assert_eq!(select(&[spec]), (vec![], vec![], vec![line]), "{spec}");
        }
    }
}
