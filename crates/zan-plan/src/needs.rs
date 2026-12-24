//! What Lake builds before it builds a module of a library: the `needs` of
//! the library, and the `extraDepTargets` of the package and of the
//! library.
//!
//! `LeanLib.recBuildExtraDepTargets` in `src/lake/Lake/Build/Library.lean`
//! asks for them, the same from v4.32.0 to v4.38.0-rc2. A target of
//! `extraDepTargets` goes through `Package.fetchTargetJob`: a library or an
//! executable there gives only its configuration, so Lake builds nothing for
//! it. A key of `needs` goes through `PartialBuildKey.fetchIn` in
//! `Build/Target/Fetch.lean`: a library or an executable with no facet gives
//! its default facet, and a module or a package with no facet builds
//! nothing.

use zan_imports::Name;
use zan_trace::{Link, StaticLib, Target, WIDGET_TARGET};

use crate::config::{Loaded, spec_name};
use crate::plan::{exe_target, has_module};

/// The raw settings of a library or of an executable, as the lakefile has
/// them.
#[derive(Debug, Clone, Default)]
pub(crate) struct Raw {
    /// `extraDepTargets` of the package, then of the library.
    pub(crate) extra: Vec<String>,
    /// `needs`.
    pub(crate) needs: Vec<String>,
    /// `defaultFacets` without the kind, or `None` for the default.
    pub(crate) facets: Option<Vec<String>>,
    /// `weakLeanArgs` of the package, then of the library
    /// (`LeanLib.weakLeanArgs`).
    pub(crate) weak_lean_args: Vec<String>,
}

/// The facets of a library, a module or a package that build nothing.
const IDLE: [&str; 10] = [
    "modules",
    "input",
    "lean",
    "header",
    "imports",
    "transImports",
    "precompileImports",
    "deps",
    "transDeps",
    "defaultModules",
];

/// The facets of a module that the job of its `.olean` file gives.
const ARTIFACTS: [&str; 11] = [
    "leanArts",
    "elabArts",
    "irArts",
    "olean",
    "olean.server",
    "olean.private",
    "ilean",
    "ir",
    "ir.sig",
    "c",
    "default",
];

/// The facets of a library that build its modules and nothing else.
const LEAN_ARTS: [&str; 3] = ["leanArts", "elabArts", "irArts"];

/// Whether zan knows what the facet of a library builds: the facets that
/// [`library`] plans.
pub(crate) fn is_known_library_facet(facet: &str) -> bool {
    IDLE.contains(&facet)
        || LEAN_ARTS.contains(&facet)
        || matches!(facet, "shared" | "static" | "static.export")
}

/// What a library needs.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Needs {
    /// The targets whose modules zan follows.
    pub(crate) targets: Vec<Target>,
    /// What else Lake builds.
    pub(crate) rest: Rest,
}

/// What targets give besides modules.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Rest {
    /// The static libraries and the executables.
    pub(crate) links: Vec<Link>,
    /// What zan does not plan, one line for each.
    pub(crate) not_planned: Vec<String>,
}

impl Rest {
    pub(crate) fn link(&mut self, link: Link) {
        if !self.links.contains(&link) {
            self.links.push(link);
        }
    }

    pub(crate) fn line(&mut self, line: String) {
        if !self.not_planned.contains(&line) {
            self.not_planned.push(line);
        }
    }

    pub(crate) fn add(&mut self, other: &Rest) {
        other.links.iter().for_each(|l| self.link(*l));
        other.not_planned.iter().for_each(|l| self.line(l.clone()));
    }
}

/// What Lake builds before the modules of the library `lib`, of the package
/// `p`, that has the settings `raw`.
pub(crate) fn needs(loaded: &Loaded, p: usize, lib: &Name, raw: &Raw) -> Needs {
    let mut out = Needs::default();
    let owner = format!("{} of {}", lib, loaded.workspace.packages[p].name);
    for name in &raw.extra {
        extra(loaded, p, name, &owner, &mut out);
    }
    for key in &raw.needs {
        need(loaded, p, key, &owner, &mut out);
    }
    out
}

/// One name of `extraDepTargets`: a target of the same package.
fn extra(loaded: &Loaded, p: usize, name: &str, owner: &str, out: &mut Needs) {
    let target = spec_name(name);
    let pkg = &loaded.workspace.packages[p];
    let known =
        pkg.libs.iter().any(|l| l.name == target) || pkg.exes.iter().any(|e| e.lib.name == target);
    if !known {
        out.other(name, owner, &other(loaded, p, &target));
    }
}

/// One key of `needs`: `[@]PACKAGE/TARGET[:FACET]`, `[PACKAGE/]+MODULE` or
/// `@PACKAGE`, with facets.
fn need(loaded: &Loaded, p: usize, key: &str, owner: &str, out: &mut Needs) {
    let mut parts = key.split(':');
    let base = parts.next().unwrap_or_default();
    let facets: Vec<&str> = parts.collect();
    let facet = match facets.as_slice() {
        [] => None,
        [one] => Some(*one),
        _ => return out.other(key, owner, "a facet of a facet"),
    };
    let (package, target) = match base.split_once('/') {
        Some((package, target)) => (package.strip_prefix('@').unwrap_or(package), target),
        None if base.is_empty() || base.starts_with('@') => {
            // A package. With no facet, Lake only looks for it.
            if facet.is_some_and(|f| !IDLE.contains(&f)) {
                out.other(key, owner, "a facet of a package");
            }
            return;
        }
        None => ("", base),
    };
    let q = if package.is_empty() {
        p
    } else {
        let name = spec_name(package);
        let packages = &loaded.workspace.packages;
        match packages.iter().position(|other| other.name == name) {
            Some(q) => q,
            None => return out.other(key, owner, "Lake finds no such package"),
        }
    };
    if let Some(module) = target.strip_prefix('+') {
        // `+MODULE` alone looks in all packages.
        let only = base.contains('/').then_some(q);
        let name = spec_name(module);
        if !has_module(loaded, only, &name) {
            return out.other(key, owner, "zan finds no such module");
        }
        match facet {
            None => {}
            // The `deps` of a module build its imports, those of a package
            // are only its configurations.
            Some(f) if IDLE.contains(&f) && f != "deps" => {}
            Some(f) if ARTIFACTS.contains(&f) => out.target(Target::Module(name)),
            Some(_) => {
                out.target(Target::Module(name));
                out.other(key, owner, "a facet of a module; zan plans only the module");
            }
        }
        return;
    }
    let name = spec_name(target);
    let pkg = &loaded.workspace.packages[q];
    if let Some(l) = pkg.libs.iter().position(|l| l.name == name) {
        match library(loaded, (q, l), facet) {
            Some((target, links, other)) => {
                if let Some(t) = target {
                    out.target(t);
                }
                for l in links {
                    out.rest.link(l);
                }
                if let Some(facets) = other {
                    let what =
                        format!("the facet {facets} of a library; zan plans only the modules");
                    out.other(key, owner, &what);
                }
            }
            None => out.other(key, owner, "a facet of a library that zan does not know"),
        }
        return;
    }
    if let Some(e) = pkg.exes.iter().position(|e| e.lib.name == name) {
        if facet.is_none_or(|f| f == "default" || f == "exe") {
            for t in exe_target(loaded, (q, e), &mut out.rest) {
                out.target(t);
            }
        } else {
            out.other(key, owner, "a facet of an executable");
        }
        return;
    }
    out.other(key, owner, &other(loaded, q, &name));
}

/// What a facet of a library builds: its modules, its static libraries, and
/// the facets that zan does not plan.
type Built = (Option<Target>, Vec<Link>, Option<String>);

/// What the library `l` of the package `p` builds with a facet, or `None`
/// for a facet that zan does not know.
fn library(loaded: &Loaded, at: (usize, usize), facet: Option<&str>) -> Option<Built> {
    let raw = &loaded.targets[at.0].libs[at.1];
    let modules = Some(Target::Library(at.0, at.1));
    Some(match facet {
        None | Some("default") => (
            Some(default_target(raw, at)),
            default_statics(raw, at),
            default_links(raw),
        ),
        Some(f) if IDLE.contains(&f) => (None, Vec::new(), None),
        Some(f) if LEAN_ARTS.contains(&f) => (modules, Vec::new(), None),
        Some("shared") => {
            let target = Target::Shared(at.0, at.1);
            (Some(target), Vec::new(), Some("shared".to_owned()))
        }
        Some(f) => (modules, vec![static_lib(f, at)?], None),
    })
}

/// The static library of a facet, if the facet is one.
pub(crate) fn static_lib(facet: &str, (package, library): (usize, usize)) -> Option<Link> {
    let export = match facet {
        "static" => false,
        "static.export" => true,
        _ => return None,
    };
    Some(Link::Static(StaticLib {
        package,
        library,
        export,
    }))
}

/// The target of `lake build LIB` for a library.
pub(crate) fn default_target(raw: &Raw, (p, l): (usize, usize)) -> Target {
    if raw.facets.iter().flatten().any(|f| f == "shared") {
        Target::Shared(p, l)
    } else {
        Target::Library(p, l)
    }
}

/// The static libraries in the default facets of a library.
pub(crate) fn default_statics(raw: &Raw, at: (usize, usize)) -> Vec<Link> {
    let facets = raw.facets.iter().flatten();
    facets.filter_map(|f| static_lib(f, at)).collect()
}

/// The default facets of a library that zan does not plan, if there are
/// any.
pub(crate) fn default_links(raw: &Raw) -> Option<String> {
    let facets: Vec<&str> = raw
        .facets
        .iter()
        .flatten()
        .map(String::as_str)
        .filter(|f| !LEAN_ARTS.contains(f) && !IDLE.contains(f))
        .filter(|f| static_lib(f, (0, 0)).is_none())
        .collect();
    (!facets.is_empty()).then(|| facets.join(", "))
}

/// What a target of the package `p` is that is no library and no
/// executable.
fn other(loaded: &Loaded, p: usize, name: &Name) -> String {
    match loaded.targets[p].others.iter().find(|(o, _)| o == name) {
        Some((_, kind)) => format!("a target of the kind {kind}"),
        // A custom target or an `extern_lib` target.
        None if loaded.targets[p].partial => {
            "a target that Lake's `translate-config` does not show".to_owned()
        }
        None => "zan finds no such target".to_owned(),
    }
}

impl Needs {
    fn target(&mut self, target: Target) {
        if !self.targets.contains(&target) {
            self.targets.push(target);
        }
    }

    fn other(&mut self, key: &str, owner: &str, what: &str) {
        // The job of `widgetJsAll` has its own lines in the plan.
        if key != WIDGET_TARGET {
            self.rest
                .line(format!("the target {key} that {owner} needs: {what}"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::loaded;

    /// The root `app`, and the package `dep-a`.
    fn sample() -> Loaded {
        loaded(&[
            (
                "app",
                r#""lean_libs": [
                    {"name": "A"}, {"name": "B"},
                    {"name": "S", "defaultFacets": ["lean_lib.shared"]},
                    {"name": "T", "defaultFacets": ["lean_lib.static", "lean_lib.leanArts"]}
                ],
                "lean_exes": [{"name": "tool", "root": "Main"}, {"name": "again", "root": "B"}],
                "custom_targets": [{"name": "gen", "kind": "custom"}]"#,
            ),
            (
                "dep-a",
                r#""lean_libs": [{"name": "D", "globs": ["D.+"]}],
                "lean_exes": [{"name": "far", "root": "D.Main"}],
                "custom_targets": [{"name": "text", "kind": "input_file"}]"#,
            ),
        ])
    }

    /// What the library `A` needs with one key in `needs`.
    fn one(key: &str) -> (Vec<Target>, Vec<String>) {
        let raw = Raw {
            needs: vec![key.to_owned()],
            ..Raw::default()
        };
        let out = needs(&sample(), 0, &Name::parse("A"), &raw);
        assert_eq!(out.rest.links, []);
        (out.targets, out.rest.not_planned)
    }

    fn line(key: &str, what: &str) -> Vec<String> {
        vec![format!("the target {key} that A of app needs: {what}")]
    }

    #[test]
    fn a_need_names_a_library() {
        let b = || vec![Target::Library(0, 1)];
        let d = || vec![Target::Library(1, 0)];
        for (key, targets) in [
            ("B", b()),
            ("app/B", b()),
            ("@app/B", b()),
            ("B:leanArts", b()),
            ("B:default", b()),
            ("dep-a/D", d()),
            ("@dep-a/D", d()),
            ("@«dep-a»/D", d()),
            // These facets build nothing.
            ("B:modules", vec![]),
            ("S:modules", vec![]),
        ] {
            assert_eq!(one(key), (targets, vec![]), "{key}");
        }
        // A library of another package needs the name of the package.
        assert_eq!(one("D"), (vec![], line("D", "zan finds no such target")));
        assert_eq!(
            one("dep-b/D"),
            (vec![], line("dep-b/D", "Lake finds no such package"))
        );
    }

    #[test]
    fn a_target_that_lake_does_not_show_has_its_own_line() {
        let loaded = loaded(&[(
            "app",
            r#""partial": true, "custom_targets": null,
               "inputs": {"lakefile": "lakefile.toml"},
               "lean_libs": [{"name": "A"}]"#,
        )]);
        let raw = Raw {
            extra: vec!["gen".to_owned()],
            ..Raw::default()
        };
        let out = needs(&loaded, 0, &Name::parse("A"), &raw);
        assert_eq!(
            out.rest.not_planned,
            line(
                "gen",
                "a target that Lake's `translate-config` does not show"
            )
        );
    }

    #[test]
    fn a_need_of_a_linked_library_has_a_line() {
        let what = |f: &str| format!("the facet {f} of a library; zan plans only the modules");
        for (key, target, facet) in [
            ("B:shared", Target::Shared(0, 1), "shared"),
            ("dep-a/D:shared", Target::Shared(1, 0), "shared"),
            // The facet comes from `defaultFacets`.
            ("S", Target::Shared(0, 2), "shared"),
        ] {
            assert_eq!(one(key), (vec![target], line(key, &what(facet))), "{key}");
        }
        assert_eq!(
            one("B:docs"),
            (
                vec![],
                line("B:docs", "a facet of a library that zan does not know")
            )
        );
    }

    #[test]
    fn a_need_names_a_static_library() {
        for (key, (package, library), export) in [
            ("B:static", (0, 1), false),
            ("B:static.export", (0, 1), true),
            ("dep-a/D:static", (1, 0), false),
            // The facet comes from `defaultFacets`.
            ("T", (0, 3), false),
        ] {
            let raw = Raw {
                needs: vec![key.to_owned()],
                ..Raw::default()
            };
            let out = needs(&sample(), 0, &Name::parse("A"), &raw);
            assert_eq!(out.targets, [Target::Library(package, library)], "{key}");
            let link = Link::Static(StaticLib {
                package,
                library,
                export,
            });
            assert_eq!(out.rest.links, [link], "{key}");
            assert_eq!(out.rest.not_planned, Vec::<String>::new(), "{key}");
        }
    }

    #[test]
    fn a_need_names_a_module_or_a_package() {
        let module = |name: &str| vec![Target::Module(Name::parse(name))];
        // With no facet, Lake only looks for the module or the package.
        for key in ["+B", "+D.X", "dep-a/+D.X", "@dep-a", "+B:imports"] {
            assert_eq!(one(key), (vec![], vec![]), "{key}");
        }
        assert_eq!(one("+B:olean"), (module("B"), vec![]));
        assert_eq!(one("dep-a/+D.X:leanArts"), (module("D.X"), vec![]));
        let what = "a facet of a module; zan plans only the module";
        for key in ["+B:o", "+B:deps", "+B:dynlib"] {
            assert_eq!(one(key), (module("B"), line(key, what)), "{key}");
        }
        for (key, what) in [
            ("+X", "zan finds no such module"),
            ("dep-a/+B:olean", "zan finds no such module"),
            ("@dep-a:release", "a facet of a package"),
            ("+B:o:x", "a facet of a facet"),
        ] {
            assert_eq!(one(key), (vec![], line(key, what)), "{key}");
        }
    }

    #[test]
    fn a_need_names_an_executable_or_another_target() {
        for (key, target, link) in [
            ("tool", Target::Executable(0, 0), (0, 0)),
            ("tool:exe", Target::Executable(0, 0), (0, 0)),
            ("dep-a/far", Target::Module(Name::parse("D.Main")), (1, 0)),
            // The root is a module of the library `B` too.
            ("again", Target::Module(Name::parse("B")), (0, 1)),
        ] {
            let raw = Raw {
                needs: vec![key.to_owned()],
                ..Raw::default()
            };
            let out = needs(&sample(), 0, &Name::parse("A"), &raw);
            assert_eq!(out.targets, [target], "{key}");
            assert_eq!(out.rest.links, [Link::Exe(link.0, link.1)], "{key}");
            assert_eq!(out.rest.not_planned, Vec::<String>::new(), "{key}");
        }
        for (key, what) in [
            ("gen", "a target of the kind custom"),
            ("dep-a/text", "a target of the kind input_file"),
            ("tool:docs", "a facet of an executable"),
        ] {
            assert_eq!(one(key), (vec![], line(key, what)), "{key}");
        }
    }

    /// `extraDepTargets` takes the configuration of a library or of an
    /// executable and builds nothing.
    #[test]
    fn an_extra_target_builds_no_library() {
        let raw = Raw {
            extra: ["B", "S", "tool", "gen"].map(str::to_owned).to_vec(),
            ..Raw::default()
        };
        let out = needs(&sample(), 0, &Name::parse("A"), &raw);
        assert_eq!(out.targets, vec![]);
        assert_eq!(
            out.rest.not_planned,
            line("gen", "a target of the kind custom")
        );
    }

    /// Each library and each executable gets its targets, also when two
    /// libraries need the same one.
    #[test]
    fn a_loaded_workspace_has_the_needs() {
        let loaded = loaded(&[(
            "app",
            r#""lean_libs": [
                {"name": "A", "needs": ["C", "C", "gen"]}, {"name": "B", "needs": ["C"]},
                {"name": "C"}
            ],
            "lean_exes": [{"name": "tool", "root": "Main", "needs": ["B"]}],
            "custom_targets": [{"name": "gen", "kind": "custom"}]"#,
        )]);
        let pkg = &loaded.workspace.packages[0];
        let c = [Target::Library(0, 2)];
        assert_eq!(pkg.libs[0].needs, c);
        assert_eq!(pkg.libs[1].needs, c);
        assert_eq!(pkg.libs[2].needs, []);
        assert_eq!(pkg.exes[0].lib.needs, [Target::Library(0, 1)]);
        assert_eq!(
            loaded.targets[0].needs,
            [(
                Name::parse("A"),
                Rest {
                    links: Vec::new(),
                    not_planned: line("gen", "a target of the kind custom"),
                }
            )]
        );
    }
}
