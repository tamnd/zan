//! `zan tree`: the packages of the workspace, as the `require`s of the
//! lakefiles connect them.

use std::collections::BTreeSet;
use std::io::{self, Write};
use std::process::ExitCode;

use serde_json::{Value, json};
use zan_cli::args::{GlobalArgs, TreeArgs};
use zan_errors::{Diagnostic, Exit};
use zan_imports::Name;
use zan_output::{Event, Mode};

use super::{Graph, NotRead, Package, Req, req_json, short_toolchain, warn_missing};
use crate::Output;
use crate::screen::{Fit, clean};

/// `zan tree`: write the tree of the packages. It uses no network.
pub(crate) fn run_tree(args: &TreeArgs, global: &GlobalArgs, out: &Output) -> ExitCode {
    out.finish(tree(args, global, out))
}

fn tree(args: &TreeArgs, global: &GlobalArgs, out: &Output) -> Result<(), Diagnostic> {
    let graph = Graph::open(global)?;
    let invert = args
        .invert
        .as_deref()
        .map(|text| graph.find(text))
        .transpose()?;
    if out.mode() == Mode::Json {
        let event = Event::new("result", out.elapsed_ms())
            .field("ok", true)
            .field("exit_code", Exit::Success.code())
            .field("elapsed_ms", out.elapsed_ms())
            .field(
                "summary",
                json!({
                    "packages": graph.packages.len(),
                    "missing": graph.packages.iter()
                        .filter(|p| matches!(p.requires, Err(NotRead::Missing { .. })))
                        .count(),
                }),
            )
            .field("data", tree_json(&graph));
        out.event(&event);
    } else {
        let lines = Lines {
            graph: &graph,
            depth: args.depth,
            toolchains: args.show_toolchains,
            seen: BTreeSet::new(),
            out: Vec::new(),
        };
        let text = lines.render(invert.as_ref(), Fit::stdout());
        let _ = io::stdout().lock().write_all(text.as_bytes());
    }
    warn_missing(&graph, out);
    Ok(())
}

/// The lines of the tree.
struct Lines<'g> {
    graph: &'g Graph,
    /// The deepest level to show. The root is level 0.
    depth: Option<usize>,
    /// Show the `lean-toolchain` of each package.
    toolchains: bool,
    /// The packages whose `require`s are already shown.
    seen: BTreeSet<Name>,
    out: Vec<String>,
}

impl Lines<'_> {
    /// The text: the tree from the root, or the tree of the packages that
    /// lead to `invert`.
    fn render(mut self, invert: Option<&Name>, fit: Fit) -> String {
        if let Some(name) = invert {
            self.node(name, 0, true);
            self.out.extend(super::not_read_lines(self.graph));
        } else {
            let root = self.graph.root.clone();
            self.node(&root, 0, false);
            let missed = self.graph.not_reached();
            if !missed.is_empty() {
                self.out.push(String::new());
                self.out
                    .push("Not reached: zan did not find which package requires these.".to_owned());
                for p in missed {
                    let line = format!("  {}", self.label(&p.entry.name, false));
                    self.out.push(line);
                }
            }
        }
        let mut text = String::new();
        for line in &self.out {
            text.push_str(&fit.line(line));
            text.push('\n');
        }
        text
    }

    /// The line of `name` at `level`, then its `require`s, or the
    /// packages that require it if `up`.
    fn node(&mut self, name: &Name, level: usize, up: bool) {
        let next: Vec<Name> = if up {
            self.parents(name)
        } else {
            self.graph
                .requires_of(name)
                .and_then(|r| r.as_ref().ok())
                .map_or_else(Vec::new, |r| {
                    r.list.iter().map(|q| q.name.clone()).collect()
                })
        };
        let repeat = !next.is_empty() && self.seen.contains(name);
        let mut line = format!("{}{}", "  ".repeat(level), self.label(name, up));
        if repeat {
            line.push_str(" (see above)");
        }
        self.out.push(line);
        if repeat || self.depth.is_some_and(|d| level >= d) {
            return;
        }
        self.seen.insert(name.clone());
        for child in &next {
            self.node(child, level + 1, up);
        }
    }

    /// The root and the packages whose lakefiles require `name`.
    fn parents(&self, name: &Name) -> Vec<Name> {
        std::iter::once(&self.graph.root)
            .chain(self.graph.packages.iter().map(|p| &p.entry.name))
            .filter(|parent| super::require_of(self.graph, parent, name).is_some())
            .cloned()
            .collect()
    }

    /// The text of a package: the name, the revision, the toolchain and
    /// what zan does not know of it.
    fn label(&self, name: &Name, up: bool) -> String {
        let graph = self.graph;
        let root_toolchain = graph.root_toolchain();
        if *name == graph.root {
            let mut text = graph.root_shown();
            if self.toolchains {
                text.push_str(&root_toolchain.map_or_else(
                    || ", no lean-toolchain".to_owned(),
                    |t| format!(", lean {t}"),
                ));
            }
            return with_not_read(text, &graph.root_requires, up);
        }
        let Some(p) = graph.package(name) else {
            return format!(
                "{} (not in {})",
                clean(&name.to_string_unescaped()),
                clean(&graph.manifest_file)
            );
        };
        let mut text = p.label();
        if self.toolchains {
            text.push_str(&package_toolchain(p, root_toolchain.as_deref()));
        }
        with_not_read(text, &p.requires, up)
    }
}

/// The toolchain part of the line of a package.
fn package_toolchain(p: &Package, root: Option<&str>) -> String {
    match (p.toolchain.as_deref().map(short_toolchain), root) {
        (None, _) if matches!(p.requires, Err(NotRead::Missing { .. })) => String::new(),
        (None, _) => ", no lean-toolchain".to_owned(),
        (Some(t), Some(r)) if t != r => format!(", lean {t}, not {r} as the root"),
        (Some(t), _) => format!(", lean {t}"),
    }
}

/// The line of a package, with what zan does not know of its `require`s.
/// An inverted tree shows the packages that require it, so the `require`s
/// of the package itself do not count there.
fn with_not_read(
    mut text: String,
    requires: &Result<super::Requires, NotRead>,
    up: bool,
) -> String {
    match requires {
        Err(e) if !up || matches!(e, NotRead::Missing { .. }) => {
            text.push_str(", ");
            text.push_str(&e.why());
        }
        Ok(r) if !up && !r.complete => {
            text.push_str(", zan cannot read all requires of its ");
            text.push_str(&clean(&r.file));
        }
        _ => {}
    }
    text
}

/// The data of the JSON result: the whole graph. `--depth` and `--invert`
/// change only the text.
fn tree_json(graph: &Graph) -> Value {
    let requires = |r: &Result<super::Requires, NotRead>| -> Value {
        match r {
            Ok(r) => Value::from(
                r.list
                    .iter()
                    .map(|q: &Req| req_json(&r.file, q))
                    .collect::<Vec<_>>(),
            ),
            Err(_) => Value::Null,
        }
    };
    let not_read = |r: &Result<super::Requires, NotRead>| -> Value {
        match r {
            Err(e) => Value::from(e.why()),
            Ok(r) if !r.complete => {
                Value::from(format!("zan cannot read all requires of its {}", r.file))
            }
            Ok(_) => Value::Null,
        }
    };
    let packages: Vec<Value> = graph
        .packages
        .iter()
        .map(|p| {
            let (rev, input_rev) = match &p.entry.source {
                zan_manifest::Source::Git { rev, input_rev, .. } => {
                    (rev.clone(), input_rev.clone())
                }
                zan_manifest::Source::Path { dir, .. } => (dir.clone(), None),
            };
            json!({
                "name": p.entry.name.to_string_unescaped(),
                "rev": rev,
                "input_rev": input_rev,
                "inherited": p.entry.inherited,
                "toolchain": p.toolchain,
                "missing": matches!(p.requires, Err(NotRead::Missing { .. })),
                "requires": requires(&p.requires),
                "not_read": not_read(&p.requires),
            })
        })
        .collect();
    let not_reached: Vec<String> = graph
        .not_reached()
        .iter()
        .map(|p| p.entry.name.to_string_unescaped())
        .collect();
    json!({
        "root": {
            "name": graph.root.to_string_unescaped(),
            "toolchain": graph.toolchain,
            "requires": requires(&graph.root_requires),
            "not_read": not_read(&graph.root_requires),
        },
        "packages": packages,
        "not_reached": not_reached,
    })
}
