//! The plan: the targets that `lake build` gets, and what Lake does with
//! each module.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::path::Path;

use serde_json::{Value, json};
use zan_imports::Name;
use zan_trace::{
    Action, Epoch, IndexConfig, IndexStats, Library, Report, Restore, Target, Unknown,
    trace_workspace, trace_workspace_with,
};

use crate::Error;
use crate::config::{Loaded, spec_name};
use crate::needs::{default_links, default_target};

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
    /// The parts of the targets that zan does not plan, such as the link
    /// of an executable.
    pub not_planned: Vec<String>,
    /// The packages whose modules need a part in `not_planned`: Lake runs
    /// a target of `needs` that zan does not plan, or the job of a custom
    /// target (npm), before it builds them. zan does not check that part
    /// against a saved trace, so it only half knows the modules of these
    /// packages that build.
    pub half_planned: Vec<Name>,
}

impl Plan {
    /// Whether the plan says what Lake does with each module of the
    /// targets: no module has a mismatch or is unknown, and zan plans
    /// each target.
    pub fn is_exact(&self) -> bool {
        self.mismatch.is_empty() && self.unknown.is_empty() && self.not_planned.is_empty()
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
                            map.insert("job".to_owned(), job.into());
                        }
                    }
                    v
                })
                .collect()
        };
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
            },
            "builds": list(&self.builds),
            "restores": list(&self.restores),
            "may_build": list(&self.may_build),
            "mismatch": list(&self.mismatch),
            "unknown": list(&self.unknown),
            "up_to_date": self.up_to_date.iter().map(ToString::to_string).collect::<Vec<_>>(),
            "not_planned": self.not_planned,
        })
    }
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
///
/// # Errors
///
/// A spec that names no target, as for [`plan`].
pub fn plan_with_reports(
    loaded: &mut Loaded,
    specs: &[String],
) -> Result<(Plan, Vec<Report>), Error> {
    plan_by(loaded, specs, trace_workspace)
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
    let mut stats = IndexStats::default();
    let (plan, _) = plan_by(loaded, specs, |ws| {
        let (reports, s) = trace_workspace_with(ws, config);
        stats = s;
        reports
    })?;
    Ok((plan, stats))
}

fn plan_by(
    loaded: &mut Loaded,
    specs: &[String],
    trace: impl FnOnce(&zan_trace::Workspace) -> Vec<Report>,
) -> Result<(Plan, Vec<Report>), Error> {
    let mut not_planned = Vec::new();
    let targets = select(loaded, specs, &mut not_planned)?;
    loaded.workspace.targets = Some(targets);
    let reports = trace(&loaded.workspace);
    let mut plan = sort(loaded, &reports);
    let (lines, half_planned) = package_lines(loaded, &reports);
    not_planned.extend(lines);
    plan.not_planned = not_planned;
    plan.half_planned = half_planned;
    Ok((plan, reports))
}

/// The lines that the packages of the reports add to `not_planned`: a
/// ProofWidgets lakefile that zan does not know, what a library needs and
/// zan does not plan, and a known custom target whose job Lake runs (npm).
/// Also the packages of the modules that need such a target or job.
fn package_lines(loaded: &Loaded, reports: &[Report]) -> (Vec<String>, Vec<Name>) {
    let ws = &loaded.workspace;
    let epoch = Epoch::for_tag(&ws.tag);
    let mut lines = Vec::new();
    let mut half = Vec::new();
    for (p, pkg) in ws.packages.iter().enumerate() {
        let mine: Vec<&Report> = reports
            .iter()
            .filter(|r| r.package.as_ref() == Some(&pkg.name))
            .collect();
        if mine.is_empty() {
            continue;
        }
        lines.extend(loaded.targets[p].not_planned.iter().cloned());
        for (name, needs) in &loaded.targets[p].needs {
            if !needs.is_empty() && mine.iter().any(|r| r.library.as_ref() == Some(name)) {
                lines.extend(needs.iter().cloned());
                if !half.contains(&pkg.name) {
                    half.push(pkg.name.clone());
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
                lines.push(dep.not_planned());
                if !half.contains(&pkg.name) {
                    half.push(pkg.name.clone());
                }
            }
        }
    }
    (lines, half)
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
fn select(
    loaded: &Loaded,
    specs: &[String],
    not_planned: &mut Vec<String>,
) -> Result<Vec<Target>, Error> {
    let mut targets = Vec::new();
    let mut add = |found: Vec<Target>| {
        for t in found {
            if !targets.contains(&t) {
                targets.push(t);
            }
        }
    };
    for spec in specs {
        add(resolve(loaded, spec, not_planned)?);
    }
    if specs.is_empty() {
        add(package_defaults(loaded, 0, not_planned)?);
    }
    Ok(targets)
}

/// One spec: `[@]TARGET[:FACET]`, `[@]PKG/TARGET`, `+MODULE` or
/// `PKG/+MODULE`.
fn resolve(
    loaded: &Loaded,
    spec: &str,
    not_planned: &mut Vec<String>,
) -> Result<Vec<Target>, Error> {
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
        not_planned.push(format!("the facet `{facet}` of `{spec}`"));
        return Ok(Vec::new());
    }
    if Path::new(base).extension().is_some_and(|ext| ext == "lean") {
        not_planned.push(format!("the file target `{spec}`"));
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
        [""] => package_defaults(loaded, 0, not_planned),
        [one] if explicit => package_defaults(loaded, package(loaded, one)?, not_planned),
        [one] => in_workspace(loaded, &spec_name(one), not_planned),
        [pkg, ""] => package_defaults(loaded, package(loaded, pkg)?, not_planned),
        [pkg, target] => {
            let p = package(loaded, pkg)?;
            match target.strip_prefix('+') {
                Some(module) => module_target(loaded, Some(p), module),
                None => in_package(loaded, p, &spec_name(target), not_planned),
            }
        }
        _ => Err(Error::new(format!(
            "the target `{spec}` has more than one `/`"
        ))),
    }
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
fn package_defaults(
    loaded: &Loaded,
    p: usize,
    not_planned: &mut Vec<String>,
) -> Result<Vec<Target>, Error> {
    let mut out = Vec::new();
    for name in &loaded.targets[p].defaults {
        out.extend(in_package(loaded, p, name, not_planned)?);
    }
    Ok(out)
}

/// `resolveTargetInPackage`: a target of the package, else a module of it.
fn in_package(
    loaded: &Loaded,
    p: usize,
    name: &Name,
    not_planned: &mut Vec<String>,
) -> Result<Vec<Target>, Error> {
    if let Some(found) = decl(loaded, p, name, not_planned) {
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
fn in_workspace(
    loaded: &Loaded,
    name: &Name,
    not_planned: &mut Vec<String>,
) -> Result<Vec<Target>, Error> {
    for p in 0..loaded.workspace.packages.len() {
        if let Some(found) = decl(loaded, p, name, not_planned) {
            return Ok(found);
        }
    }
    if let Some(p) = loaded
        .workspace
        .packages
        .iter()
        .position(|p| &p.name == name)
    {
        return package_defaults(loaded, p, not_planned);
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
pub(crate) fn exe_root(
    loaded: &Loaded,
    p: usize,
    e: usize,
    not_planned: &mut Vec<String>,
) -> Vec<Target> {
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
            not_planned.push(format!(
                "the root module {} of the executable {}: the library {} of {} has it too, \
                 with other settings or in another package",
                exe.root, exe.lib.name, lib.name, packages[*q].name
            ));
            Vec::new()
        }
    }
}

/// The target declaration `name` of the package `p`, if there is one.
fn decl(
    loaded: &Loaded,
    p: usize,
    name: &Name,
    not_planned: &mut Vec<String>,
) -> Option<Vec<Target>> {
    let pkg = &loaded.workspace.packages[p];
    if let Some(l) = pkg.libs.iter().position(|l| &l.name == name) {
        let raw = &loaded.targets[p].libs[l];
        if let Some(facets) = default_links(raw) {
            not_planned.push(format!(
                "the default facet {facets} of the library {name}; zan plans only the modules"
            ));
        }
        return Some(vec![default_target(raw, (p, l))]);
    }
    if let Some(e) = pkg.exes.iter().position(|exe| &exe.lib.name == name) {
        not_planned.push(format!(
            "the link of the executable {name}; zan plans only its modules"
        ));
        return Some(exe_root(loaded, p, e, not_planned));
    }
    let targets = &loaded.targets[p];
    let (_, kind) = targets.others.iter().find(|(other, _)| other == name)?;
    not_planned.push(format!("the {kind} target {name} of {}", pkg.name));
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
        let (lines, half) = package_lines(&loaded, &reports);
        assert_eq!(
            lines,
            ["the target gen that W of widgets needs: a target of the kind custom"]
        );
        assert_eq!(half, [Name::parse("widgets")]);
        // With no module of the library in the plan, the need is not part
        // of it.
        let (lines, half) = package_lines(&loaded, &reports[1..]);
        assert_eq!(lines, Vec::<String>::new());
        assert_eq!(half, Vec::<Name>::new());
    }
}
