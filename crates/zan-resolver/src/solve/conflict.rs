//! The error for requirements that do not agree.

use std::collections::{BTreeSet, HashSet};

use pubgrub::{DerivationTree, External};
use zan_errors::{Code, Diagnostic};

use super::graph::Graph;
use super::{Node, SolveError, Tree, shown};

/// Requirements that no revisions fit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Conflict {
    /// Z0401 for commits, or Z0403 for toolchains.
    pub code: Code,
    /// What does not agree.
    pub message: String,
}

impl Conflict {
    pub(super) fn to_diagnostic(&self) -> Diagnostic {
        Diagnostic::new(self.code, self.message.clone())
    }
}

/// Make the error for a graph with no solution. It names the packages in
/// the leaves of the tree of the solver.
pub(super) fn explain(graph: &Graph, tree: &Tree) -> SolveError {
    let mut names = BTreeSet::new();
    let mut code = Code::NoSolution;
    let mut broken = None;
    let mut seen = HashSet::new();
    let mut todo = vec![tree];
    while let Some(tree) = todo.pop() {
        match tree {
            DerivationTree::Derived(d) => {
                if d.shared_id.is_none_or(|id| seen.insert(id)) {
                    todo.extend([&*d.cause1, &*d.cause2]);
                }
            }
            DerivationTree::External(External::Custom(Node::Pkg(p), ..)) => {
                let cands = graph.pkgs[*p].cands.iter();
                broken = broken.or_else(|| cands.into_iter().find_map(|c| c.meta.broken.clone()));
            }
            DerivationTree::External(External::FromDependencyOf(Node::Pkg(p), _, node, _)) => {
                names.insert(*p);
                if *node == Node::Toolchain {
                    code = Code::ToolchainConflict;
                }
            }
            DerivationTree::External(_) => {}
        }
    }
    match broken {
        Some(e) if names.is_empty() => SolveError::Read(e),
        _ => {
            let names: Vec<String> = names.iter().map(|p| shown(&graph.pkgs[*p].name)).collect();
            SolveError::Conflict(Box::new(Conflict {
                code,
                message: format!("The requirements of {} do not agree", names.join(", ")),
            }))
        }
    }
}
