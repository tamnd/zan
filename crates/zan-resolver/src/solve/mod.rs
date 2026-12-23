//! Choose the dependencies with a search, and explain conflicts.
//!
//! [`resolve`](crate::resolve) does what `lake update` does: for each
//! package, the first revision that it meets wins, and a requirement that
//! does not fit is ignored. [`solve`] searches for revisions that fit all
//! the requirements, with the `PubGrub` algorithm. When there are none, the
//! error names the requirements that do not agree and the `require` that
//! ends the conflict. It writes the same `lake-manifest.json`, so
//! `lake build` uses the result as it is. [`complete`] gives the changes to
//! the disk for a solution.
//!
//! # Rules
//!
//! 1. The `require`s of the root decide the package and the commit, as in
//!    Lake. The requirements of other packages on the same name do not
//!    count. A version range can take each Reservoir version in the range,
//!    newest first by date. A version whose commit is gone does not count.
//!    Lake stops if that is the newest one. In `lake update NAME`, the
//!    other direct entries of the manifest stay.
//! 2. Each direct dependency has a requirement for each package that it
//!    needs itself. A tag, a commit or a version range admits only its
//!    commits. A branch moves, so it also admits the other commits of the
//!    same repository. But it moves forward, so a commit with an older
//!    `lean-toolchain` does not fit.
//! 3. All other entries of the manifests of dependencies are only
//!    preferences: the solver takes the commit of the first chosen package
//!    that lists the package, direct dependencies first, as Lake does. If
//!    that commit does not fit, it takes the next one. A commit that only
//!    a version that is not chosen lists comes last. If indirect
//!    dependencies list each other, the solver chooses one of them before
//!    it knows what the others list.
//! 4. The toolchain must be good for each direct dependency, by the rule
//!    of `lake update`: it is not older than the `lean-toolchain` of the
//!    dependency, or the same if the dependency has `fixedToolchain`. Lake
//!    cannot compare a release with a nightly version, so such a pair does
//!    not fit. `lake update` only gives a warning for it. The
//!    solver takes the oldest toolchain that fits and is not older than
//!    the toolchain of the project. With no toolchain update it takes only
//!    the toolchain of the project. [`Options::exact_toolchain`] asks for
//!    the same toolchain in each direct dependency.
//!
//! # Why a conflict is a proof
//!
//! `PubGrub` remembers each range of a package that has no good candidate,
//! and uses this fact for all later choices. This is correct only if the
//! candidates of a package do not depend on the choices. They do not: the
//! solver reads all the candidates before it searches, and the versions
//! that it chooses change only the order in which it tries them. The
//! candidates of an indirect dependency are the commits in the manifests
//! of all the candidates of the other packages. The solver first tries
//! with fewer candidates. But it reports a conflict, or takes a commit
//! that Lake does not take, only after a search with all of them.
//!
//! # What the solver cannot see
//!
//! The requirements of a dependency come from its `lake-manifest.json`,
//! because only Lean can read a `lakefile.lean`. This loses some facts:
//!
//! - A manifest that is older than its lakefile gives the old
//!   requirements.
//! - A version range of a dependency is only one commit in its manifest.
//! - With no manifest, the solver reads a `lakefile.toml`. With only a
//!   `lakefile.lean`, the requirements are unknown. The solver goes on and
//!   gives [`Notice::RequirementsUnknown`].
//!
//! A solution only says that the requirements agree. It does not say that
//! the packages compile together.

mod complete;
mod conflict;
mod graph;

use std::cell::RefCell;
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::convert::Infallible;
use std::fmt;

use pubgrub::{
    Dependencies, DependencyProvider, DerivationTree, PackageResolutionStatistics, PubGrubError,
    Ranges,
};
use zan_errors::{Code, Diagnostic};
use zan_imports::Name;
use zan_manifest::{Manifest, PackageEntry};
use zan_version::lake::ToolchainVer;

use crate::error::{Error, Shown};
use crate::source::Source;
use crate::{Input, UpdateEpoch};
use graph::{Gather, Graph, index, short_commit};

pub use complete::{Completed, complete};
pub use conflict::{Conflict, Fix};

/// How the solver differs from its default rules.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Options {
    /// Each direct dependency must have the toolchain of the project in
    /// its `lean-toolchain`, so that the caches have its build. Few real
    /// projects fit this rule.
    pub exact_toolchain: bool,
}

/// The result of [`solve`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Solution {
    /// The new manifest.
    pub manifest: Manifest,
    /// The text of the new manifest, as Lake writes it.
    pub text: String,
    /// The toolchain that fits, if the project or a dependency has one.
    pub toolchain: Option<ToolchainVer>,
    /// The chosen packages, in the order of the manifest.
    pub picks: Vec<Pick>,
    /// The messages to show.
    pub notices: Vec<Notice>,
}

/// A chosen package.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pick {
    /// The entry in the manifest.
    pub entry: PackageEntry,
    /// Where the revision comes from.
    pub origin: Origin,
    /// The toolchain in its `lean-toolchain`.
    pub toolchain: Option<ToolchainVer>,
}

/// Where a candidate comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Origin {
    /// The old manifest of the project.
    Locked,
    /// A tag.
    Tag {
        /// The name of the tag.
        name: String,
    },
    /// The tip of a branch.
    Branch {
        /// The name of the branch.
        name: String,
    },
    /// A commit hash in a `require`.
    Commit,
    /// A version on Reservoir.
    Reservoir {
        /// The version.
        version: String,
    },
    /// The manifest of another package.
    Pin {
        /// The other package.
        by: String,
    },
    /// A directory.
    Path,
}

impl fmt::Display for Origin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Origin::Locked => f.write_str("the manifest of the project"),
            Origin::Tag { name } => write!(f, "the tag {}", code(name)),
            Origin::Branch { name } => write!(f, "the branch {}", code(name)),
            Origin::Commit => f.write_str("a commit hash"),
            Origin::Reservoir { version } => write!(f, "version {} on Reservoir", Shown(version)),
            Origin::Pin { by } => write!(f, "the manifest of {}", code(by)),
            Origin::Path => f.write_str("a directory"),
        }
    }
}

/// A message about a solution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Notice {
    /// The solver does not know what a package needs. Packages can be
    /// missing in the solution.
    RequirementsUnknown {
        /// The package.
        name: String,
        /// Why they are not known.
        reason: String,
    },
    /// `lake update` takes another commit, which does not fit all the
    /// requirements.
    NotLakesChoice {
        /// The package.
        name: String,
        /// The commit that the solver chose.
        commit: String,
        /// The commit that Lake chooses.
        lake: String,
        /// The package whose manifest has the commit of Lake.
        by: String,
    },
}

impl fmt::Display for Notice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Notice::RequirementsUnknown { name, reason } => write!(
                f,
                "The requirements of {} are unknown: {}",
                code(name),
                Shown(reason)
            ),
            Notice::NotLakesChoice {
                name,
                commit,
                lake,
                by,
            } => write!(
                f,
                "lake update would choose {} {} (from the manifest of {}); zan chose {}",
                code(name),
                Shown(&short_commit(lake)),
                code(by),
                Shown(&short_commit(commit))
            ),
        }
    }
}

/// A failure of [`solve`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SolveError {
    /// The solver cannot read what it needs, or a `require` of the root
    /// names something that does not exist. The errors are those of
    /// [`resolve`](crate::resolve).
    Read(Error),
    /// No revisions fit all the requirements.
    Conflict(Box<Conflict>),
}

impl SolveError {
    /// The zan code of the error.
    pub fn code(&self) -> Code {
        match self {
            SolveError::Read(e) => e.code(),
            SolveError::Conflict(c) => c.code,
        }
    }

    /// Make a diagnostic for the error.
    pub fn to_diagnostic(&self) -> Diagnostic {
        match self {
            SolveError::Read(e) => e.to_diagnostic(),
            SolveError::Conflict(c) => c.to_diagnostic(),
        }
    }
}

impl fmt::Display for SolveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SolveError::Read(e) => e.fmt(f),
            SolveError::Conflict(c) => f.write_str(&c.message),
        }
    }
}

impl std::error::Error for SolveError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            SolveError::Read(e) => Some(e),
            SolveError::Conflict(_) => None,
        }
    }
}

/// Choose revisions that fit all the requirements of a workspace.
///
/// The solver takes the same input as [`resolve`](crate::resolve), but it
/// does not look at [`Input::clones`]. See the [module](self) for the rules.
/// The same input and the same answers of the source give the same result.
///
/// # Errors
///
/// [`SolveError::Conflict`] when no revisions fit, and
/// [`SolveError::Read`] for the failures of the source.
pub fn solve(
    input: &Input,
    epoch: UpdateEpoch,
    options: Options,
    source: &mut dyn Source,
) -> Result<Solution, SolveError> {
    match attempt(input, None, epoch, options, source) {
        Ok(solution) => Ok(solution),
        Err(Failure::Read(e)) => Err(SolveError::Read(e)),
        Err(Failure::NoSolution(graph, tree)) => Err(conflict::explain(
            input, epoch, options, source, &graph, &tree,
        )),
    }
}

type Tree = DerivationTree<Node, Ranges<u32>, &'static str>;

/// Why one run of the solver has no solution.
enum Failure {
    Read(Error),
    NoSolution(Box<Graph>, Box<Tree>),
}

/// Read the graph and solve it. The graph first has one version for each
/// version range, and few manifests of indirect dependencies. It gets more
/// until there is a solution with the commits that Lake takes. So the usual
/// case reads few files, and an old version is chosen only if it must be.
/// Only the graph with all the candidates can prove that there is no
/// solution, or that a commit of Lake does not fit.
fn attempt(
    input: &Input,
    toolchain: Option<&ToolchainVer>,
    epoch: UpdateEpoch,
    options: Options,
    source: &mut dyn Source,
) -> Result<Solution, Failure> {
    let mut gather = Gather {
        input,
        epoch,
        options,
        source,
        toolchain: toolchain.cloned(),
        limit: 1,
        full: false,
        more: false,
        metas: HashMap::new(),
    };
    loop {
        let graph = gather.graph().map_err(Failure::Read)?;
        match search(&graph) {
            // The commit of Lake can fit with a candidate that was not read.
            Ok(chosen) if !graph.more || is_lakes(&graph, &chosen) => {
                return Ok(finish(input, epoch, &graph, &chosen));
            }
            Err(tree) if !graph.more => {
                return Err(Failure::NoSolution(Box::new(graph), tree));
            }
            _ => {}
        }
        gather.limit *= 2;
        gather.full = true;
    }
}

/// A package of the `PubGrub` problem.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Node {
    Root,
    Toolchain,
    Pkg(usize),
}

impl fmt::Display for Node {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self, f)
    }
}

/// The set of these numbers, which are in order.
fn set(items: impl Iterator<Item = u32>) -> Ranges<u32> {
    items.fold(Ranges::empty(), |all, i| {
        all.union(&Ranges::between(i, i + 1))
    })
}

struct Provider<'g> {
    graph: &'g Graph,
    /// The place of each package in the order of the choices.
    places: Vec<usize>,
    /// The choices for the packages before the last one.
    chosen: RefCell<BTreeMap<usize, u32>>,
}

impl DependencyProvider for Provider<'_> {
    type P = Node;
    type V = u32;
    type VS = Ranges<u32>;
    type M = &'static str;
    type Priority = (u8, Reverse<usize>);
    type Err = Infallible;

    fn prioritize(
        &self,
        node: &Node,
        _: &Ranges<u32>,
        _: &PackageResolutionStatistics,
    ) -> Self::Priority {
        match node {
            Node::Root => (3, Reverse(0)),
            Node::Pkg(p) if *p < self.graph.directs => (2, Reverse(*p)),
            // The newest versions first, then a toolchain for them.
            Node::Toolchain => (1, Reverse(0)),
            Node::Pkg(p) => (0, Reverse(self.places[*p])),
        }
    }

    fn choose_version(&self, node: &Node, range: &Ranges<u32>) -> Result<Option<u32>, Infallible> {
        let count = match node {
            Node::Root => 1,
            Node::Toolchain => self.graph.toolchains.len(),
            Node::Pkg(p) => self.graph.pkgs[*p].cands.len(),
        };
        let first = (0..index(count)).find(|c| range.contains(c));
        let Node::Pkg(p) = node else { return Ok(first) };
        // The choices for the packages after this one are of an old try.
        let before = |q: &usize| self.places[*q] < self.places[*p];
        self.chosen.borrow_mut().retain(|q, _| before(q));
        let choice = lakes_order(self.graph, &self.chosen.borrow(), *p)
            .into_iter()
            .map(|(_, c)| c)
            .find(|c| range.contains(c))
            .or(first);
        if let Some(c) = choice {
            self.chosen.borrow_mut().insert(*p, c);
        }
        Ok(choice)
    }

    fn get_dependencies(
        &self,
        node: &Node,
        version: &u32,
    ) -> Result<Dependencies<Node, Ranges<u32>, &'static str>, Infallible> {
        let graph = self.graph;
        let all = |p: usize| set(0..index(graph.pkgs[p].cands.len()));
        let mut deps: Vec<(Node, Ranges<u32>)> = Vec::new();
        match node {
            Node::Toolchain => {}
            Node::Root => {
                deps.extend((0..graph.directs).map(|p| (Node::Pkg(p), all(p))));
                if !graph.toolchains.is_empty() {
                    deps.push((Node::Toolchain, set(0..index(graph.toolchains.len()))));
                }
            }
            Node::Pkg(p) => {
                let cand = &graph.pkgs[*p].cands[*version as usize];
                if cand.meta.broken.is_some() {
                    return Ok(Dependencies::Unavailable("cannot be used"));
                }
                if *p < graph.directs && !graph.toolchains.is_empty() {
                    let good = accepted(graph, &cand.meta);
                    deps.push((Node::Toolchain, set(good.into_iter())));
                }
                for claim in cand.claims.iter().filter(|c| c.needs) {
                    // A name that is two times in a manifest: the first one
                    // counts, as in Lake.
                    if let Some(target) = claim.target
                        && target != *p
                        && deps.iter().all(|(n, _)| *n != Node::Pkg(target))
                    {
                        deps.push((Node::Pkg(target), set(claim.allowed.iter().copied())));
                    }
                }
            }
        }
        Ok(Dependencies::Available(deps.into_iter().collect()))
    }
}

/// The toolchains that are good for a candidate.
fn accepted(graph: &Graph, meta: &graph::Meta) -> Vec<u32> {
    let all = graph.toolchains.iter().enumerate();
    all.filter(|(_, tc)| graph.accepts(tc, meta))
        .map(|(i, _)| index(i))
        .collect()
}

/// The chosen packages in the order of Lake: the direct dependencies, then
/// what they need.
fn in_order(graph: &Graph, chosen: &BTreeMap<usize, u32>) -> Vec<usize> {
    let mut order: Vec<usize> = (0..graph.directs).collect();
    let mut i = 0;
    while i < order.len() {
        let p = order[i];
        let cand = chosen.get(&p).map(|c| &graph.pkgs[p].cands[*c as usize]);
        for claim in cand.iter().flat_map(|c| &c.claims).filter(|c| c.needs) {
            if let Some(target) = claim.target
                && !order.contains(&target)
            {
                order.push(target);
            }
        }
        i += 1;
    }
    order
}

/// The candidates of a package in the manifests of the other chosen
/// packages, with that package. Lake takes the first one.
fn lakes_order(graph: &Graph, chosen: &BTreeMap<usize, u32>, package: usize) -> Vec<(usize, u32)> {
    if package < graph.directs {
        return Vec::new();
    }
    let mut found = Vec::new();
    for p in in_order(graph, chosen) {
        if let Some(c) = chosen.get(&p).filter(|_| p != package) {
            let claims = graph.pkgs[p].cands[*c as usize].claims.iter();
            let picks = claims.filter(|c| c.target == Some(package));
            found.extend(picks.flat_map(|c| c.picks.iter().flatten().map(|c| (p, *c))));
        }
    }
    found
}

/// Whether each indirect dependency has the commit that Lake takes. Then
/// more candidates do not change the solution.
fn is_lakes(graph: &Graph, chosen: &BTreeMap<usize, u32>) -> bool {
    chosen.range(graph.directs..).all(|(p, c)| {
        let first = lakes_order(graph, chosen, *p).first().map(|(_, c)| *c);
        graph.pkgs[*p].settled || first == Some(*c)
    })
}

/// The place of each package in the order of the choices. The direct
/// dependencies come first. Each other package comes after all the packages
/// that can list it, so the solver knows all the preferences for it. If
/// packages list each other, the first one of the graph comes first.
fn places(graph: &Graph) -> Vec<usize> {
    let mut listers = vec![BTreeSet::new(); graph.pkgs.len()];
    for (p, pkg) in graph.pkgs.iter().enumerate().skip(graph.directs) {
        let claims = pkg.cands.iter().flat_map(|c| &c.claims);
        for target in claims.filter_map(|c| c.target).filter(|t| *t != p) {
            listers[target].insert(p);
        }
    }
    let mut places: Vec<usize> = (0..graph.directs).collect();
    let mut rest: Vec<usize> = (graph.directs..graph.pkgs.len()).collect();
    places.resize(graph.pkgs.len(), 0);
    for place in graph.directs..graph.pkgs.len() {
        let free = |p: &usize| rest.iter().all(|q| !listers[*p].contains(q));
        let next = rest.iter().position(free).unwrap_or(0);
        places[rest.remove(next)] = place;
    }
    places
}

/// Solve the graph. The result has the candidate of each chosen package.
fn search(graph: &Graph) -> Result<BTreeMap<usize, u32>, Box<Tree>> {
    let provider = Provider {
        graph,
        places: places(graph),
        chosen: RefCell::default(),
    };
    match pubgrub::resolve(&provider, Node::Root, 0u32) {
        Ok(selected) => Ok(selected
            .into_iter()
            .filter_map(|(node, c)| match node {
                Node::Pkg(p) => Some((p, c)),
                _ => None,
            })
            .collect()),
        Err(PubGrubError::NoSolution(tree)) => Err(Box::new(tree)),
        // The provider has no errors of its own.
        Err(e) => unreachable!("{e}"),
    }
}

/// Write the manifest of a solution, in the order of Lake.
fn finish(
    input: &Input,
    epoch: UpdateEpoch,
    graph: &Graph,
    chosen: &BTreeMap<usize, u32>,
) -> Solution {
    let cand = |p: usize| &graph.pkgs[p].cands[chosen[&p] as usize];
    let order = in_order(graph, chosen);
    let mut picks = Vec::new();
    let mut notices = Vec::new();
    for &p in &order {
        let (pkg, own) = (&graph.pkgs[p], cand(p));
        // Two manifests can have the same commit with another `inputRev`.
        // Lake keeps the entry that it meets first.
        let met = order
            .iter()
            .flat_map(|q| &cand(*q).claims)
            .filter(|c| c.target == Some(p))
            .flat_map(|c| c.picks.iter().zip(&c.offers))
            .find(|(pick, _)| **pick == Some(chosen[&p]));
        let offer = match met {
            Some((_, offer)) if p >= graph.directs && own.offer.origin != Origin::Locked => offer,
            _ => &own.offer,
        };
        let mut entry = offer.entry.clone();
        entry.config_file.clone_from(&own.offer.entry.config_file);
        entry
            .manifest_file
            .clone_from(&own.offer.entry.manifest_file);
        picks.push(Pick {
            entry,
            origin: offer.origin.clone(),
            toolchain: own.meta.toolchain.clone(),
        });
        notices.extend(own.meta.unknown.clone());
        if let Some((by, lake)) = lakes_order(graph, chosen, p).first().copied()
            && lake != chosen[&p]
            && let (Some(commit), Some(lake)) =
                (own.offer.commit(), pkg.cands[lake as usize].offer.commit())
        {
            notices.push(Notice::NotLakesChoice {
                name: pkg.name.to_string_unescaped(),
                commit: commit.to_owned(),
                lake: lake.to_owned(),
                by: graph.pkgs[by].name.to_string_unescaped(),
            });
        }
    }
    let fits = |tc: &&ToolchainVer| (0..graph.directs).all(|p| graph.accepts(tc, &cand(p).meta));
    let format = epoch.format();
    let root = &input.root;
    let manifest = Manifest {
        version: format.version(),
        name: root.name.clone(),
        lake_dir: root.lake_dir.clone(),
        packages_dir: Some(root.packages_dir.clone()),
        fixed_toolchain: root.fixed_toolchain,
        packages: picks.iter().map(|p| p.entry.clone()).collect(),
    };
    Solution {
        text: manifest.to_text(format),
        manifest,
        toolchain: graph.toolchains.iter().find(fits).cloned(),
        picks,
        notices,
    }
}

/// Text from other people as code in a message.
fn code(text: &str) -> String {
    format!("`{}`", Shown(text))
}

/// The name of a package in a message.
fn shown(name: &Name) -> String {
    code(&name.to_string_unescaped())
}
