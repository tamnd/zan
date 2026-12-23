//! Explain why the requirements do not agree, and find a change that ends
//! the conflict.
//!
//! The solver gives a tree of requirements. The message names the package
//! that they do not agree on, each requirement, who makes it and the file
//! that it is in. Then [`Search`] tries changes of the root and
//! solves again. The hint shows only a change that ends the conflict. This
//! does not say that the packages compile together.

use std::collections::{BTreeMap, BTreeSet, HashSet};

use pubgrub::{DerivationTree, External};
use zan_errors::{Code, Diagnostic};
use zan_version::lake::ToolchainVer;

use super::graph::{Cand, Graph, Offer, short_commit};
use super::{Failure, Node, Options, Origin, SolveError, Tree, accepted, attempt, code, shown};
use crate::error::Shown;
use crate::path::extension;
use crate::require::lean_repr;
use crate::select::{self, ToolchainMatch, Wanted, short};
use crate::source::Source;
use crate::{Input, InputVer, Require, RequireSource, UpdateEpoch};

/// The most requirements that a message lists.
const MAX_FACTS: usize = 6;
/// The most changes that a hint has.
const MAX_FIXES: usize = 3;
/// The most times that the solver runs again to find the hint.
const MAX_TRIES: usize = 16;

/// Requirements that no revisions fit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Conflict {
    /// Z0401 for commits, Z0403 for toolchains, or Z0405 when two packages
    /// want one name from different repositories.
    pub code: Code,
    /// What does not agree.
    pub message: String,
    /// The requirements, each with its package and its file.
    pub details: Vec<String>,
    /// Changes that together end the conflict. The solver found a solution
    /// with them. Empty if it did not find such changes.
    pub fixes: Vec<Fix>,
    hint: String,
}

impl Conflict {
    pub(super) fn to_diagnostic(&self) -> Diagnostic {
        let start = Diagnostic::new(self.code, self.message.clone());
        self.details
            .iter()
            .fold(start, |d, detail| d.detail(detail.clone()))
            .hint(self.hint.clone())
    }
}

/// A change that ends a conflict.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Fix {
    /// Put this `require` in the lakefile of the project, in place of the
    /// `require` with the same name if there is one.
    Require(Require),
    /// Put this toolchain in the `lean-toolchain` of the project.
    Toolchain(ToolchainVer),
    /// Update all the packages, not only the packages in the command.
    UpdateAll,
}

/// Why the solver has no solution.
struct Clash {
    /// What the requirements do not agree on.
    about: Option<Node>,
    /// The packages whose requirements do not agree, and for each one the
    /// candidates that the solver looked at.
    parents: BTreeMap<usize, BTreeSet<u32>>,
    /// The candidates that cannot be used.
    broken: BTreeSet<(usize, u32)>,
}

/// Make the error for a graph with no solution.
pub(super) fn explain(
    input: &Input,
    epoch: UpdateEpoch,
    options: Options,
    source: &mut dyn Source,
    graph: &Graph,
    tree: &Tree,
) -> SolveError {
    let clash = Clash::new(graph, tree);
    if clash.about.is_none()
        && clash.parents.is_empty()
        && let Some((p, c)) = clash.broken.first()
        && let Some(e) = &cand(graph, *p, *c).meta.broken
    {
        return SolveError::Read(e.clone());
    }
    let (code, message) = clash.headline(graph);
    let mut details = clash.facts(graph);
    if let Some(asks) = asks(input, graph, &clash) {
        details.push(asks);
    }
    let mut search = Search {
        epoch,
        options,
        source,
        tries: MAX_TRIES,
    };
    let state = State {
        input: input.clone(),
        toolchain: None,
        fixes: Vec::new(),
    };
    let fixes = search.fixes(&state, graph, &clash).unwrap_or_default();
    let hint = hint(input, graph, &clash, &fixes);
    SolveError::Conflict(Box::new(Conflict {
        code,
        message,
        details,
        fixes,
        hint,
    }))
}

fn cand(graph: &Graph, p: usize, c: u32) -> &Cand {
    &graph.pkgs[p].cands[c as usize]
}

/// The candidates of `node` that the candidate `c` of `p` admits.
fn admits(graph: &Graph, p: usize, c: u32, node: Node) -> Option<BTreeSet<u32>> {
    let cand = cand(graph, p, c);
    match node {
        Node::Root => None,
        Node::Toolchain => {
            let any = p < graph.directs && cand.meta.toolchain.is_some();
            any.then(|| accepted(graph, &cand.meta).into_iter().collect())
        }
        Node::Pkg(q) => {
            let mut claims = cand.claims.iter().filter(|c| c.needs);
            let claim = claims.find(|c| c.target == Some(q))?;
            Some(claim.allowed.iter().copied().collect())
        }
    }
}

impl Clash {
    fn new(graph: &Graph, tree: &Tree) -> Clash {
        // Who needs what, in the leaves of the tree.
        let mut needs: BTreeMap<(u8, usize), BTreeMap<usize, BTreeSet<u32>>> = BTreeMap::new();
        let mut broken = BTreeSet::new();
        let mut seen = HashSet::new();
        let mut todo = vec![tree];
        while let Some(tree) = todo.pop() {
            match tree {
                DerivationTree::Derived(d) => {
                    if d.shared_id.is_none_or(|id| seen.insert(id)) {
                        todo.extend([&*d.cause1, &*d.cause2]);
                    }
                }
                DerivationTree::External(External::Custom(Node::Pkg(p), set, _)) => {
                    let all = 0..graph.pkgs[*p].cands.len();
                    let bad = all.map(super::index).filter(|c| set.contains(c));
                    broken.extend(bad.map(|c| (*p, c)));
                }
                DerivationTree::External(External::FromDependencyOf(
                    Node::Pkg(p),
                    set,
                    node,
                    _,
                )) => {
                    // Packages come before the toolchain in a message.
                    let key = match node {
                        Node::Root => continue,
                        Node::Pkg(q) => (0, *q),
                        Node::Toolchain => (1, 0),
                    };
                    let all = 0..graph.pkgs[*p].cands.len();
                    let cands = all.map(super::index).filter(|c| set.contains(c));
                    let parents = needs.entry(key).or_default();
                    parents.entry(*p).or_default().extend(cands);
                }
                DerivationTree::External(_) => {}
            }
        }
        let node = |key: &(u8, usize)| match key {
            (0, q) => Node::Pkg(*q),
            _ => Node::Toolchain,
        };
        // The packages that say something about the node, if nothing fits
        // all of them.
        let empty = |key: &(u8, usize)| {
            let node = node(key);
            let mut left: Option<BTreeSet<u32>> = None;
            let mut parents = BTreeMap::new();
            for (p, cands) in &needs[key] {
                let sets = cands.iter().filter_map(|c| admits(graph, *p, *c, node));
                let set: BTreeSet<u32> = sets.flatten().collect();
                left = Some(match left {
                    Some(left) => left.intersection(&set).copied().collect(),
                    None => set,
                });
                parents.insert(*p, cands.clone());
            }
            (left.is_some_and(|l| l.is_empty())).then_some((node, parents))
        };
        if let Some((node, all)) = needs.keys().find_map(empty) {
            // Two packages are enough for the message if they disagree.
            let set = |p: &usize| -> BTreeSet<u32> {
                let sets = all[p].iter().filter_map(|c| admits(graph, *p, *c, node));
                sets.flatten().collect()
            };
            let list: Vec<usize> = all.keys().copied().collect();
            let alone = list.iter().find(|p| set(p).is_empty()).map(|p| vec![*p]);
            let pair = || {
                let pairs = (list.iter().enumerate())
                    .flat_map(|(i, a)| list[i + 1..].iter().map(move |b| vec![*a, *b]));
                pairs
                    .into_iter()
                    .find(|ab| set(&ab[0]).is_disjoint(&set(&ab[1])))
            };
            let few = alone.or_else(pair).unwrap_or(list);
            let mut parents = all;
            parents.retain(|p, _| few.contains(p));
            return Clash {
                about: Some(node),
                parents,
                broken,
            };
        }
        let mut parents: BTreeMap<usize, BTreeSet<u32>> = BTreeMap::new();
        // With no single cause, the message has each requirement where the
        // packages can disagree.
        for (key, from) in &needs {
            let about = |p: usize, c: u32| match admits(graph, p, c, node(key)) {
                Some(set) => match node(key) {
                    Node::Pkg(q) => set.len() < graph.pkgs[q].cands.len(),
                    _ => set.len() < graph.toolchains.len(),
                },
                None => false,
            };
            for (p, cands) in from {
                if cands.iter().any(|c| about(*p, *c)) {
                    parents.entry(*p).or_default().extend(cands);
                }
            }
        }
        Clash {
            about: None,
            parents,
            broken,
        }
    }

    /// The repositories that the parents want for the package `q`.
    fn repos(&self, graph: &Graph, q: usize) -> BTreeSet<usize> {
        let parents = self.parents.iter();
        parents
            .flat_map(|(p, cands)| cands.iter().map(|c| admits(graph, *p, *c, Node::Pkg(q))))
            .flatten()
            .flatten()
            .map(|c| cand(graph, q, c).repo)
            .collect()
    }

    fn headline(&self, graph: &Graph) -> (Code, String) {
        let names: Vec<String> = self
            .parents
            .keys()
            .map(|p| shown(&graph.pkgs[*p].name))
            .collect();
        let all = list(&names);
        match self.about {
            Some(Node::Pkg(q)) => {
                let name = shown(&graph.pkgs[q].name);
                if self.repos(graph, q).len() > 1 {
                    let text = format!("{all} need {name} from different repositories");
                    (Code::NameConflict, text)
                } else {
                    let text = format!("{all} need different commits of {name}");
                    (Code::NoSolution, text)
                }
            }
            Some(_) if names.len() > 1 => (
                Code::ToolchainConflict,
                format!("{all} need different Lean versions"),
            ),
            Some(_) => (
                Code::ToolchainConflict,
                format!("{all} needs another Lean version than your project"),
            ),
            None if names.len() > 1 => (
                Code::NoSolution,
                format!("{all} have no versions that fit all the requirements"),
            ),
            None => (
                Code::NoSolution,
                format!("{all} has no version that fits all the requirements"),
            ),
        }
    }

    /// The requirements, one for each line.
    fn facts(&self, graph: &Graph) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for (p, cands) in &self.parents {
            for &c in cands {
                let own = cand(graph, *p, c);
                let who = label(graph, *p, c);
                let nodes = match self.about {
                    Some(node) => vec![node],
                    None => (0..graph.pkgs.len())
                        .map(Node::Pkg)
                        .chain([Node::Toolchain])
                        .collect(),
                };
                for node in nodes {
                    let Some(set) = admits(graph, *p, c, node) else {
                        continue;
                    };
                    if let Node::Pkg(q) = node {
                        if self.about.is_none() && set.len() == graph.pkgs[q].cands.len() {
                            continue;
                        }
                        let claims = own.claims.iter().filter(|c| c.target == Some(q));
                        out.extend(claims.take(1).map(|claim| {
                            let name = shown(&graph.pkgs[q].name);
                            let from = match claim.offers[0].url() {
                                Some(url) if self.repos(graph, q).len() > 1 => {
                                    format!(" from {}", code(url))
                                }
                                _ => String::new(),
                            };
                            let (ask, file) = (&claim.ask, code(&claim.file));
                            format!("{who} needs {name}{from} {ask}: see its {file}")
                        }));
                    } else {
                        if self.about.is_none() && set.len() == graph.toolchains.len() {
                            continue;
                        }
                        if let Some(tc) = &own.meta.toolchain {
                            let tc = self.lean(graph, tc);
                            let only = if own.meta.fixed || graph.exact_toolchain {
                                " and no other version"
                            } else {
                                " or newer"
                            };
                            out.push(format!(
                                "{who} needs Lean {tc}{only}: see its `lean-toolchain`"
                            ));
                        }
                    }
                }
            }
        }
        for (p, c) in &self.broken {
            if let Some(e) = &cand(graph, *p, *c).meta.broken {
                let text = e.to_string();
                let first = text.lines().next().unwrap_or_default();
                out.push(format!("{} cannot be used: {first}", label(graph, *p, *c)));
            }
        }
        let more = out.len().saturating_sub(MAX_FACTS);
        if more > 1 {
            out.truncate(MAX_FACTS);
            out.push(format!("and {more} more requirements"));
        }
        if !matches!(self.about, Some(Node::Pkg(_)))
            && let Some(have) = &graph.have
            && self.toolchain_facts(graph)
        {
            let have = self.lean(graph, have);
            out.push(format!(
                "Your project has Lean {have}: see `lean-toolchain`"
            ));
        }
        if self.about == Some(Node::Toolchain) {
            let all = self.toolchains(graph);
            let pairs = (all.iter().enumerate())
                .flat_map(|(i, a)| all[i + 1..].iter().map(move |b| (*a, *b)));
            let no_order = |(a, b): &(&ToolchainVer, &ToolchainVer)| !a.le(b) && !b.le(a);
            out.extend(pairs.into_iter().find(no_order).map(|(a, b)| {
                let (a, b) = (self.lean(graph, a), self.lean(graph, b));
                format!("Lake cannot tell which of {a} and {b} is newer")
            }));
        }
        out
    }

    /// A toolchain in a message. The name has the origin if another
    /// toolchain of the message differs only in the origin.
    fn lean(&self, graph: &Graph, toolchain: &ToolchainVer) -> String {
        let name = short(toolchain);
        let all = self.toolchains(graph);
        if all.iter().any(|tc| *tc != toolchain && short(tc) == name) {
            return code(&toolchain.to_string());
        }
        code(&name)
    }

    /// The toolchain of the project and the toolchains of the parents.
    fn toolchains<'g>(&self, graph: &'g Graph) -> Vec<&'g ToolchainVer> {
        let mut out: Vec<&ToolchainVer> = graph.have.iter().collect();
        for (p, cands) in &self.parents {
            for tc in cands
                .iter()
                .filter_map(|c| cand(graph, *p, *c).meta.toolchain.as_ref())
            {
                if !out.contains(&tc) {
                    out.push(tc);
                }
            }
        }
        out
    }

    /// Whether the message is about the toolchain.
    fn toolchain_facts(&self, graph: &Graph) -> bool {
        let mut all = self
            .parents
            .iter()
            .flat_map(|(p, cs)| cs.iter().map(|c| (*p, *c)));
        all.any(|(p, c)| {
            admits(graph, p, c, Node::Toolchain).is_some_and(|s| s.len() < graph.toolchains.len())
                || (self.about == Some(Node::Toolchain))
        })
    }
}

/// `a`, `b` and `c`.
fn list(names: &[String]) -> String {
    match names {
        [] => "the packages".to_owned(),
        [one] => one.clone(),
        [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
    }
}

/// A package in a message, with its version if the solver looked at more
/// than one.
fn label(graph: &Graph, p: usize, c: u32) -> String {
    let pkg = &graph.pkgs[p];
    let name = shown(&pkg.name);
    if pkg.cands.len() < 2 {
        return name;
    }
    let offer = &cand(graph, p, c).offer;
    match (&offer.origin, offer.commit()) {
        (Origin::Reservoir { version }, _) if version != "0.0.0" => {
            format!("{name} {}", Shown(version))
        }
        (_, Some(commit)) => format!("{name} ({})", short_commit(commit)),
        _ => name,
    }
}

/// What the root says about the packages of the message.
fn asks(input: &Input, graph: &Graph, clash: &Clash) -> Option<String> {
    let mut all: BTreeSet<usize> = clash.parents.keys().copied().collect();
    all.extend(clash.broken.iter().map(|(p, _)| *p));
    let asks: Vec<String> = all
        .into_iter()
        .filter(|p| *p < graph.directs)
        .map(|p| format!("{} {}", shown(&graph.pkgs[p].name), graph.pkgs[p].ask))
        .collect();
    let file = code(&input.root.config_file);
    (!asks.is_empty()).then(|| format!("Your {file} requires {}", list(&asks)))
}

/// The input with some changes.
#[derive(Clone)]
struct State {
    input: Input,
    toolchain: Option<ToolchainVer>,
    fixes: Vec<Fix>,
}

impl State {
    fn with(&self, fix: Fix) -> State {
        let mut new = self.clone();
        match &fix {
            Fix::Require(dep) => {
                let requires = &mut new.input.root.requires;
                match requires.iter_mut().rfind(|r| r.name == dep.name) {
                    Some(old) => *old = dep.clone(),
                    None => requires.push(dep.clone()),
                }
            }
            Fix::Toolchain(tc) => new.toolchain = Some(tc.clone()),
            Fix::UpdateAll => new.input.to_update.clear(),
        }
        new.fixes.push(fix);
        new
    }
}

struct Search<'a> {
    epoch: UpdateEpoch,
    options: Options,
    source: &'a mut dyn Source,
    tries: usize,
}

impl Search<'_> {
    /// Find changes that give a solution: first one change, then a change
    /// for the conflict that is left after it.
    fn fixes(&mut self, state: &State, graph: &Graph, clash: &Clash) -> Option<Vec<Fix>> {
        let mut failed = Vec::new();
        for fix in self.ideas(state, graph, clash) {
            self.tries = self.tries.checked_sub(1)?;
            let new = state.with(fix);
            let toolchain = new.toolchain.as_ref();
            match attempt(&new.input, toolchain, self.epoch, self.options, self.source) {
                Ok(_) => return Some(new.fixes),
                Err(Failure::NoSolution(graph, tree)) => {
                    let clash = Clash::new(&graph, &tree);
                    failed.push((new, graph, clash));
                }
                Err(Failure::Read(_)) => {}
            }
        }
        if state.fixes.len() + 1 >= MAX_FIXES {
            return None;
        }
        let mut failed = failed.into_iter();
        failed.find_map(|(new, graph, clash)| self.fixes(&new, &graph, &clash))
    }

    /// The changes to try, best first.
    fn ideas(&mut self, state: &State, graph: &Graph, clash: &Clash) -> Vec<Fix> {
        let mut out = Vec::new();
        if !state.input.to_update.is_empty() {
            out.push(Fix::UpdateAll);
        }
        let have = graph.have.as_ref();
        if let Some(Node::Pkg(q)) = clash.about {
            // Many packages have a tag for each Lean version. The tags for
            // one version usually agree.
            for &p in clash.parents.keys().filter(|p| **p < graph.directs) {
                out.extend(have.and_then(|tc| self.other_revision(graph, p, tc)));
            }
            // A `require` in the root wins over all the requirements.
            let mut wanted: BTreeSet<u32> = BTreeSet::new();
            for (p, cands) in &clash.parents {
                let sets = cands
                    .iter()
                    .filter_map(|c| admits(graph, *p, *c, Node::Pkg(q)));
                wanted.extend(sets.flatten());
            }
            let mut wanted: Vec<&Cand> = wanted.iter().map(|c| cand(graph, q, *c)).collect();
            let newer = |a: &Cand, b: &Cand| match (&a.meta.toolchain, &b.meta.toolchain) {
                (Some(a), Some(b)) => b.zan_lt(a),
                (a, b) => a.is_some() && b.is_none(),
            };
            // Few items, and toolchains have only a partial order.
            for i in 0..wanted.len() {
                let best = (i..wanted.len())
                    .find(|&a| !(i..wanted.len()).any(|b| newer(wanted[b], wanted[a])));
                let cand = wanted.remove(best.unwrap_or(i));
                wanted.insert(i, cand);
            }
            out.extend(wanted.into_iter().filter_map(|c| pin(&c.offer)));
        }
        let toolchains = clash.toolchains(graph);
        if state.toolchain.is_none() && clash.toolchain_facts(graph) {
            let newer = toolchains
                .iter()
                .filter(|tc| have.is_some_and(|have| have.zan_lt(tc)));
            out.extend(newer.map(|tc| Fix::Toolchain((*tc).clone())));
        }
        if clash.toolchain_facts(graph) {
            for &p in clash.parents.keys().filter(|p| **p < graph.directs) {
                for tc in &toolchains {
                    out.extend(self.other_revision(graph, p, tc));
                }
            }
            // Lake cannot compare a release with a nightly version. Then the
            // release of a dependency is good for a project too.
            if let Some(have) = have.filter(|_| state.toolchain.is_none()) {
                let no_order = |tc: &&&ToolchainVer| {
                    matches!(tc, ToolchainVer::Release(_)) && !tc.le(have) && !have.le(tc)
                };
                let releases = toolchains.iter().filter(no_order);
                out.extend(releases.map(|tc| Fix::Toolchain((*tc).clone())));
            }
        }
        let mut new: Vec<Fix> = Vec::new();
        for fix in out {
            if !state.fixes.contains(&fix) && !new.contains(&fix) {
                new.push(fix);
            }
        }
        new
    }

    /// The `require` of the package `p` with the revision that
    /// [`select::select`] finds for the toolchain.
    fn other_revision(&mut self, graph: &Graph, p: usize, tc: &ToolchainVer) -> Option<Fix> {
        let pkg = &graph.pkgs[p];
        let cand = pkg.cands.first()?;
        if cand.meta.toolchain.as_ref() == Some(tc) {
            return None;
        }
        let zan_manifest::Source::Git { url, sub_dir, .. } = &cand.offer.entry.source else {
            return None;
        };
        let wanted = Wanted {
            name: &pkg.name.to_string_unescaped(),
            url,
            sub_dir: sub_dir.as_deref(),
            versions: &[],
            mathlib: false,
        };
        let found = select::select(&wanted, tc, ToolchainMatch::Strict, self.source).ok()?;
        let mut offer = cand.offer.clone();
        if let zan_manifest::Source::Git { input_rev, .. } = &mut offer.entry.source {
            *input_rev = Some(found.rev);
        }
        offer.tagged = true;
        pin(&offer)
    }
}

/// The `require` that takes this commit: by its tag if it has one.
fn pin(offer: &Offer) -> Option<Fix> {
    let zan_manifest::Source::Git {
        url,
        rev,
        input_rev,
        sub_dir,
    } = &offer.entry.source
    else {
        return None;
    };
    let rev = match input_rev {
        Some(input) if offer.tagged => input,
        _ => rev,
    };
    Some(Fix::Require(Require {
        name: offer.entry.name.clone(),
        scope: String::new(),
        version: InputVer::Git(rev.clone()),
        source: Some(RequireSource::Git {
            url: url.clone(),
            rev: Some(rev.clone()),
            sub_dir: sub_dir.clone(),
        }),
    }))
}

/// The hint: what to change, with the text to write.
fn hint(input: &Input, graph: &Graph, clash: &Clash, fixes: &[Fix]) -> String {
    let file = code(&input.root.config_file);
    if fixes.is_empty() {
        let direct = clash.parents.keys().filter(|p| **p < graph.directs);
        let names: Vec<String> = direct.map(|p| shown(&graph.pkgs[*p].name)).collect();
        return if names.is_empty() {
            format!("Change the `require`s in {file}")
        } else {
            format!("Use another `rev` of {} in {file}", names.join(" or "))
        };
    }
    let mut out = Vec::new();
    for fix in fixes {
        out.push(match fix {
            Fix::UpdateAll => "Update all packages, and not only some of them".to_owned(),
            Fix::Toolchain(tc) => format!("Write {} in `lean-toolchain`", code(&tc.to_string())),
            Fix::Require(dep) => {
                let name = code(&dep.pretty_name());
                let old = input.root.requires.iter().any(|r| r.name == dep.name);
                let start = if old {
                    format!("Change the `require` of {name} in {file} to")
                } else {
                    format!(
                        "Add a `require` of {name} to {file}, so that all packages use one commit"
                    )
                };
                let lines = require_text(dep, extension(&input.root.config_file) == Some("lean"));
                format!("{start}:\n    {}", lines.join("\n    "))
            }
        });
    }
    out.join("\n  Then: ")
}

/// The lines of a `require` for a lakefile.
fn require_text(dep: &Require, lean: bool) -> Vec<String> {
    let Some(RequireSource::Git { url, rev, sub_dir }) = &dep.source else {
        return Vec::new();
    };
    // The escapes of `lean_repr` for the usual characters are also escapes
    // of TOML.
    let rev = lean_repr(rev.as_deref().unwrap_or_default());
    let (url, dir) = (lean_repr(url), sub_dir.as_deref().map(lean_repr));
    if lean {
        let dir = dir.map_or(String::new(), |d| format!(" / {d}"));
        return vec![format!("require {} from git {url} @ {rev}{dir}", dep.name)];
    }
    let mut out = vec![
        "[[require]]".to_owned(),
        format!("name = {}", lean_repr(&dep.pretty_name())),
        format!("git = {url}"),
        format!("rev = {rev}"),
    ];
    out.extend(dir.map(|d| format!("subDir = {d}")));
    out
}
