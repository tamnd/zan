//! `zan why`: the chains of `require`s from the root to a package, and
//! which manifest or `require` set its pin.

use std::collections::BTreeSet;
use std::io::{self, Write};
use std::process::ExitCode;

use serde_json::{Value, json};
use zan_cli::args::{GlobalArgs, WhyArgs};
use zan_errors::{Diagnostic, Exit};
use zan_imports::Name;
use zan_manifest::DEFAULT_MANIFEST_FILE;
use zan_output::{Event, Mode};
use zan_resolver::origin::Origin;

use super::{Graph, Req, not_read_lines, require_of, warn_missing};
use crate::Output;
use crate::screen::{Fit, clean};

/// The number of chains that the text shows.
const TEXT_CHAINS: usize = 10;

/// The number of chains that the JSON result gives.
const JSON_CHAINS: usize = 1000;

/// The number of chains that zan counts. A graph of Lake packages is
/// small, but the count of chains can grow fast with its depth.
const COUNT_LIMIT: usize = 100_000;

/// `zan why <package>`: write the chains of `require`s to the package. It
/// uses no network.
pub(crate) fn run_why(args: &WhyArgs, global: &GlobalArgs, out: &Output) -> ExitCode {
    match why(args, global, out) {
        Ok(()) => Exit::Success.into(),
        Err(Fail::Usage(message)) => out.error(&message, Exit::Usage),
        Err(Fail::Error(diagnostic)) => out.finish(Err(diagnostic)),
    }
}

/// Why `zan why` stops.
enum Fail {
    /// The argument is a module name.
    Usage(String),
    /// The workspace or the package is not there.
    Error(Diagnostic),
}

impl From<Diagnostic> for Fail {
    fn from(diagnostic: Diagnostic) -> Self {
        Fail::Error(diagnostic)
    }
}

fn why(args: &WhyArgs, global: &GlobalArgs, out: &Output) -> Result<(), Fail> {
    let graph = Graph::open(global)?;
    let name = match graph.find(&args.name) {
        Ok(name) => name,
        Err(_) if is_module(&args.name) => {
            return Err(Fail::Usage(format!(
                "`zan why` takes a package name. zan cannot show the imports that lead to a module \
                 such as {} yet",
                clean(&args.name)
            )));
        }
        Err(diagnostic) => return Err(diagnostic.into()),
    };
    let found = chains(&graph, &name, JSON_CHAINS);
    let owner = graph.pin_owner(&name);
    if out.mode() == Mode::Json {
        let event = Event::new("result", out.elapsed_ms())
            .field("ok", true)
            .field("exit_code", Exit::Success.code())
            .field("elapsed_ms", out.elapsed_ms())
            .field("summary", json!({"chains": found.total}))
            .field("data", why_json(&graph, &name, owner.as_ref(), &found));
        out.event(&event);
    } else {
        let fit = Fit::stdout();
        let mut text = String::new();
        for line in why_lines(&graph, &name, owner.as_ref(), &found) {
            text.push_str(&fit.line(&line));
            text.push('\n');
        }
        let _ = io::stdout().lock().write_all(text.as_bytes());
    }
    warn_missing(&graph, out);
    Ok(())
}

/// Whether the text looks like a module name, such as `Mathlib.Data.Nat`:
/// parts that start with a capital letter, with a `.` between them.
fn is_module(text: &str) -> bool {
    text.contains('.')
        && text
            .split('.')
            .all(|part| part.chars().next().is_some_and(char::is_uppercase))
}

/// A chain of `require`s from the root: each package with its `require`
/// of the next package.
type Chain = Vec<(Name, Req)>;

/// The chains that [`chains`] found.
#[derive(Debug, Default)]
struct Found {
    /// The first chains, at most the limit of the caller.
    chains: Vec<Chain>,
    /// The count of all chains.
    total: usize,
    /// The walk stopped at [`COUNT_LIMIT`] or [`VISIT_LIMIT`], so there
    /// can be more chains than `total`.
    cut: bool,
}

/// The number of packages that the walk of [`chains`] visits at most. In
/// a graph with cycles a path can end with no chain, so the count of
/// chains alone does not stop the walk.
const VISIT_LIMIT: usize = 1_000_000;

/// The chains from the root to `target` in the graph, at most `limit` of
/// them.
fn chains(graph: &Graph, target: &Name, limit: usize) -> Found {
    let names: Vec<&Name> = std::iter::once(&graph.root)
        .chain(graph.packages.iter().map(|p| &p.entry.name))
        .collect();
    chains_in(&graph.root, target, limit, &names, &|name| {
        graph
            .requires_of(name)
            .and_then(|r| r.as_ref().ok())
            .map_or(&[][..], |r| r.list.as_slice())
    })
}

/// The chains from `root` to `target`, with `requires` for the `require`s
/// of each of `names`. The walk visits only the packages that lead to
/// `target`, so packages that do not lead to it cost no time.
fn chains_in<'g>(
    root: &Name,
    target: &Name,
    limit: usize,
    names: &[&'g Name],
    requires: &dyn Fn(&Name) -> &'g [Req],
) -> Found {
    struct Walk<'w, 'g> {
        target: &'w Name,
        limit: usize,
        leads: BTreeSet<&'g Name>,
        requires: &'w dyn Fn(&Name) -> &'g [Req],
        path: Chain,
        on_path: BTreeSet<Name>,
        visits: usize,
        found: Found,
    }
    impl Walk<'_, '_> {
        fn visit(&mut self, name: &Name) {
            if self.found.cut || self.on_path.contains(name) {
                return;
            }
            self.visits += 1;
            if self.visits > VISIT_LIMIT {
                self.found.cut = true;
                return;
            }
            self.on_path.insert(name.clone());
            for req in (self.requires)(name) {
                if req.name != *self.target && !self.leads.contains(&req.name) {
                    continue;
                }
                self.path.push((name.clone(), req.clone()));
                if req.name == *self.target {
                    self.found.total += 1;
                    if self.found.chains.len() < self.limit {
                        self.found.chains.push(self.path.clone());
                    }
                    if self.found.total >= COUNT_LIMIT {
                        self.found.cut = true;
                    }
                } else {
                    self.visit(&req.name);
                }
                self.path.pop();
                if self.found.cut {
                    break;
                }
            }
            self.on_path.remove(name);
        }
    }
    if target == root {
        return Found::default();
    }
    // The packages that lead to the target: a walk back from it.
    let mut leads: BTreeSet<&Name> = BTreeSet::new();
    let mut todo = vec![target];
    while let Some(child) = todo.pop() {
        for &parent in names {
            if !leads.contains(parent) && requires(parent).iter().any(|r| r.name == *child) {
                leads.insert(parent);
                todo.push(parent);
            }
        }
    }
    if !leads.contains(root) {
        return Found::default();
    }
    let mut walk = Walk {
        target,
        limit,
        leads,
        requires,
        path: Vec::new(),
        on_path: BTreeSet::new(),
        visits: 0,
        found: Found::default(),
    };
    walk.visit(root);
    walk.found
}

/// The name of a package as Lake prints it, with no control characters.
fn shown(name: &Name) -> String {
    clean(&name.to_string_unescaped())
}

/// The lakefile of `parent`, as zan read it.
fn file_of(graph: &Graph, parent: &Name) -> String {
    graph
        .requires_of(parent)
        .and_then(|r| r.as_ref().ok())
        .map_or_else(String::new, |r| clean(&r.file))
}

/// `file:line`, or the file alone if zan does not know the line.
fn place(file: &str, line: Option<usize>) -> String {
    match line {
        Some(line) => format!("{file}:{line}"),
        None => file.to_owned(),
    }
}

/// The package whose pin or `require` won, and what to say of it.
fn owner_text(graph: &Graph, name: &Name, owner: Option<&Origin>) -> (Option<Name>, String) {
    match owner {
        Some(Origin::Manifest(o)) => {
            let file = graph
                .package(o)
                .and_then(|p| p.entry.manifest_file.clone())
                .unwrap_or_else(|| DEFAULT_MANIFEST_FILE.to_owned());
            (
                Some(o.clone()),
                format!("pinned by {} of {}", clean(&file), shown(o)),
            )
        }
        Some(Origin::Require(o)) => {
            let line = require_of(graph, o, name).and_then(|r| r.line);
            (
                Some(o.clone()),
                format!(
                    "pinned by {} of {}",
                    place(&file_of(graph, o), line),
                    shown(o)
                ),
            )
        }
        None => (None, format!("pinned by {}", clean(&graph.manifest_file))),
    }
}

/// The text of `zan why`.
fn why_lines(graph: &Graph, name: &Name, owner: Option<&Origin>, found: &Found) -> Vec<String> {
    let Some(package) = graph.package(name) else {
        return vec![format!(
            "{} is the root package of the workspace",
            shown(name)
        )];
    };
    let (winner, pinned) = owner_text(graph, name, owner);
    let mut lines = vec![format!("{}, {pinned}", package.label())];
    if found.chains.is_empty() && !found.cut {
        lines.push(format!("  zan found no require of {}", shown(name)));
    }
    for chain in found.chains.iter().take(TEXT_CHAINS) {
        let text = chain_text(graph, chain);
        let last = chain.last().map(|(parent, _)| parent);
        let mark = match (&winner, last) {
            (Some(winner), Some(last)) if winner != last => match owner {
                Some(Origin::Manifest(_)) => {
                    format!("   (not used: the pin of {} wins)", shown(winner))
                }
                _ => format!("   (not used: the require of {} wins)", shown(winner)),
            },
            _ => String::new(),
        };
        lines.push(format!("  {text}{mark}"));
    }
    let more = found.total.saturating_sub(TEXT_CHAINS);
    let json = if found.total > TEXT_CHAINS {
        format!(". Use --json to see up to {JSON_CHAINS} of them")
    } else {
        String::new()
    };
    if found.cut {
        lines.push(format!(
            "  and {more} or more other chains: zan stopped the search at its limit{json}"
        ));
    } else if more > 0 {
        lines.push(format!("  and {more} more chains{json}"));
    }
    lines.extend(not_read_lines(graph));
    lines
}

/// A chain as text, such as
/// `root (lakefile.toml:10) -> mathlib "v4.35.0" (lakefile.lean:9) -> batteries "main"`.
fn chain_text(graph: &Graph, chain: &Chain) -> String {
    let mut parts = Vec::with_capacity(chain.len() + 1);
    let mut asked: Option<&str> = None;
    let quoted =
        |rev: Option<&str>| rev.map_or_else(String::new, |rev| format!(" \"{}\"", clean(rev)));
    for (parent, req) in chain {
        parts.push(format!(
            "{}{} ({})",
            shown(parent),
            quoted(asked),
            place(&file_of(graph, parent), req.line)
        ));
        asked = req.rev.as_deref();
    }
    if let Some((_, req)) = chain.last() {
        parts.push(format!("{}{}", shown(&req.name), quoted(asked)));
    }
    parts.join(" -> ")
}

/// The data of the JSON result.
fn why_json(graph: &Graph, name: &Name, owner: Option<&Origin>, found: &Found) -> Value {
    let winner = match owner {
        Some(Origin::Manifest(o) | Origin::Require(o)) => Some(o),
        None => None,
    };
    let pinned_by = match owner {
        Some(Origin::Manifest(o)) => json!({
            "kind": "manifest",
            "package": o.to_string_unescaped(),
            "file": graph
                .package(o)
                .and_then(|p| p.entry.manifest_file.clone())
                .unwrap_or_else(|| DEFAULT_MANIFEST_FILE.to_owned()),
        }),
        Some(Origin::Require(o)) => json!({
            "kind": "require",
            "package": o.to_string_unescaped(),
            "file": file_of(graph, o),
            "line": require_of(graph, o, name).and_then(|r| r.line),
        }),
        None => Value::Null,
    };
    let chains: Vec<Value> = found
        .chains
        .iter()
        .map(|chain| {
            let steps: Vec<Value> = chain
                .iter()
                .map(|(parent, req)| {
                    json!({
                        "package": parent.to_string_unescaped(),
                        "file": file_of(graph, parent),
                        "line": req.line,
                        "rev": req.rev,
                    })
                })
                .collect();
            let used = winner.map(|w| chain.last().is_some_and(|(parent, _)| parent == w));
            json!({"steps": steps, "used": used})
        })
        .collect();
    let (rev, input_rev) = match graph.package(name).map(|p| &p.entry.source) {
        Some(zan_manifest::Source::Git { rev, input_rev, .. }) => {
            (Some(rev.clone()), input_rev.clone())
        }
        Some(zan_manifest::Source::Path { dir, .. }) => (Some(dir.clone()), None),
        None => (None, None),
    };
    let not_read: Vec<Value> = graph
        .not_read()
        .into_iter()
        .map(|(package, why)| json!({"package": package, "why": why}))
        .collect();
    json!({
        "package": name.to_string_unescaped(),
        "root": *name == graph.root,
        "rev": rev,
        "input_rev": input_rev,
        "pinned_by": pinned_by,
        "chains": chains,
        "chains_total": found.total,
        "chains_cut": found.cut,
        "not_read": not_read,
    })
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    /// 30 layers of 2 packages. Each package requires both packages of the
    /// next layer, so there are 2^30 paths from the first layer to the
    /// last. The root requires `target` and the first layer, and the
    /// last layer requires `last`.
    fn layers() -> (Vec<Name>, BTreeMap<Name, Vec<Req>>) {
        let req = |text: &str| Req {
            name: Name::from_strs([text]),
            line: Some(1),
            rev: None,
        };
        let mut requires = BTreeMap::new();
        requires.insert(
            Name::from_strs(["root"]),
            vec![req("target"), req("p0a"), req("p0b")],
        );
        for layer in 0..30 {
            let next = if layer == 29 {
                vec![req("last")]
            } else {
                vec![
                    req(&format!("p{}a", layer + 1)),
                    req(&format!("p{}b", layer + 1)),
                ]
            };
            for side in ["a", "b"] {
                requires.insert(Name::from_strs([format!("p{layer}{side}")]), next.clone());
            }
        }
        requires.insert(Name::from_strs(["target"]), Vec::new());
        requires.insert(Name::from_strs(["last"]), Vec::new());
        (requires.keys().cloned().collect(), requires)
    }

    fn find(target: &str) -> Found {
        let (names, requires) = layers();
        let names: Vec<&Name> = names.iter().collect();
        chains_in(
            &Name::from_strs(["root"]),
            &Name::from_strs([target]),
            JSON_CHAINS,
            &names,
            &|name| requires.get(name).map_or(&[][..], Vec::as_slice),
        )
    }

    #[test]
    fn packages_that_do_not_lead_to_the_target_cost_nothing() {
        let start = std::time::Instant::now();
        let found = find("target");
        assert_eq!((found.total, found.cut, found.chains.len()), (1, false, 1));
        assert!(start.elapsed() < std::time::Duration::from_secs(5));
    }

    #[test]
    fn the_walk_stops_at_the_limit() {
        let found = find("last");
        assert!(found.cut);
        assert_eq!(found.total, COUNT_LIMIT);
        assert_eq!(found.chains.len(), JSON_CHAINS);
    }

    #[test]
    fn a_cycle_ends() {
        let req = |text: &str| Req {
            name: Name::from_strs([text]),
            line: None,
            rev: None,
        };
        let mut requires = BTreeMap::new();
        requires.insert(Name::from_strs(["root"]), vec![req("a")]);
        requires.insert(Name::from_strs(["a"]), vec![req("b"), req("t")]);
        requires.insert(Name::from_strs(["b"]), vec![req("a")]);
        let names: Vec<Name> = requires.keys().cloned().collect();
        let names: Vec<&Name> = names.iter().collect();
        let root = Name::from_strs(["root"]);
        let found = chains_in(&root, &Name::from_strs(["t"]), 10, &names, &|name| {
            requires.get(name).map_or(&[][..], Vec::as_slice)
        });
        assert_eq!((found.total, found.cut), (1, false));
    }
}
