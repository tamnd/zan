//! Choose a revision of a Git package for the toolchain of the project.
//!
//! [`resolve`](crate::resolve) does what `lake update` does with the
//! `require`s that are there. When zan writes the `require` itself
//! (`zan add` with no revision, `zan upgrade`, `zan update
//! --toolchain-update`), [`select`] chooses the revision: one whose
//! `lean-toolchain` is the toolchain of the project, so that the caches
//! of the toolchain have its build.
//!
//! The candidates, best first:
//!
//! 1. The tag named after the release of the toolchain, for example
//!    `v4.37.1` for `leanprover/lean4:v4.37.1`, if its `lean-toolchain`
//!    is the toolchain.
//! 2. The Reservoir versions whose toolchain is the toolchain, newest by
//!    date. The resolver reads the `lean-toolchain` of the revision too,
//!    because the answers of Reservoir are untrusted. A version with no
//!    tag is written as the default branch, with the commit in the
//!    manifest.
//! 3. The other tags whose `lean-toolchain` is the toolchain. Only the
//!    [`TAGS_TO_CHECK`] newest tags are read, newest first in zan's order
//!    of versions ([`StdVer::zan_cmp`]).
//! 4. The tip of the default branch, if its `lean-toolchain` is the
//!    toolchain.
//! 5. With [`ToolchainMatch::SameMinor`], the default, and a project with
//!    a stable release: the candidate that rules 1 to 4 give for the
//!    release with the next lower patch number and the same minor number,
//!    and so on. For example, `v4.37.0` for `v4.37.1`. A note names the
//!    toolchain that the candidate was made for. zan does not do this for
//!    Mathlib or for a package that needs Mathlib, because the cache of
//!    Mathlib fits only the exact toolchain.
//! 6. Only with [`ToolchainMatch::Prefer`]: the candidate with the newest
//!    toolchain that is older than the toolchain and of the same kind,
//!    with the warning Z0407. The warning names the newest revision and
//!    the toolchain that it needs.
//!
//! With no match, the error is Z0404, or Z0406 for Mathlib.
//! [`ToolchainMatch::Ignore`] takes the tip of the default branch and
//! reads nothing.
//!
//! All the reads go through the [`Source`]: the refs of the remote, and
//! `lean-toolchain` at a commit, under `subDir`.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use zan_errors::{Code, Diagnostic};
use zan_reservoir::Version;
use zan_version::lake::{StdVer, ToolchainVer};

use crate::error::Shown;
use crate::path::{Refusal, check_inside, join, normalize};
use crate::source::{Location, Ref, Refs, Source, SourceError};

/// The number of other tags that rule 3 reads.
pub const TAGS_TO_CHECK: usize = 20;

/// The number of tags or toolchains that an error lists.
const NEAREST: usize = 3;

/// How strictly the toolchain of a candidate must match. No setting changes
/// this yet, so a message must not name one.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum ToolchainMatch {
    /// The same toolchain if there is one, else a stable release of the same
    /// minor version with a lower patch number, with a note.
    #[default]
    SameMinor,
    /// Only a revision with the same toolchain.
    Strict,
    /// The same toolchain if there is one, else an older toolchain of the
    /// same kind, with a warning.
    Prefer,
    /// The tip of the default branch, with no check.
    Ignore,
}

/// A Git package to choose a revision of.
#[derive(Debug, Clone, Copy)]
pub struct Wanted<'a> {
    /// The name of the package, for messages.
    pub name: &'a str,
    /// The URL of the repository.
    pub url: &'a str,
    /// The directory of the package in the repository.
    pub sub_dir: Option<&'a str>,
    /// The Reservoir versions of the package, newest first. Empty if the
    /// package is not on Reservoir.
    pub versions: &'a [Version],
    /// The package is Mathlib. Its error with no match is Z0406, and
    /// [`ToolchainMatch::SameMinor`] is the same as
    /// [`ToolchainMatch::Strict`].
    pub mathlib: bool,
}

/// Why a candidate was chosen.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Rule {
    /// Rule 1: the tag named after the release of the toolchain.
    ReleaseTag,
    /// Rule 2: a Reservoir version with the toolchain.
    Reservoir,
    /// Rule 3: another tag with the toolchain.
    OtherTag,
    /// Rule 4: the tip of the default branch, with the toolchain.
    BranchTip,
    /// Rule 5: a candidate for a lower patch release of the same minor
    /// version.
    SameMinor,
    /// Rule 6: a candidate with an older toolchain.
    Older,
    /// [`ToolchainMatch::Ignore`]: the tip of the default branch, not
    /// checked.
    Unchecked,
}

/// A message about a choice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Notice {
    /// A newer version needs another toolchain.
    NewerNeedsToolchain {
        /// The package.
        name: String,
        /// The tag of the newer version.
        rev: String,
        /// The toolchain that it needs.
        toolchain: ToolchainVer,
        /// The toolchain of the project.
        have: ToolchainVer,
    },
    /// No candidate has the toolchain, so the choice has a lower patch
    /// release of the same minor version ([`Rule::SameMinor`]).
    SameMinor {
        /// The package.
        name: String,
        /// The chosen revision.
        rev: String,
        /// Its toolchain.
        toolchain: ToolchainVer,
        /// The toolchain of the project.
        have: ToolchainVer,
    },
    /// No candidate has the toolchain, so the choice has an older one
    /// ([`Rule::Older`]).
    OlderToolchain {
        /// The package.
        name: String,
        /// The chosen revision.
        rev: String,
        /// Its toolchain.
        toolchain: ToolchainVer,
        /// The toolchain of the project.
        have: ToolchainVer,
        /// The newest revision (the newest tag, or the tip of the default
        /// branch if there are no tags) and its toolchain, if it is not
        /// the chosen revision and has a `lean-toolchain`.
        newest: Option<(String, ToolchainVer)>,
    },
}

impl Notice {
    /// The diagnostic to show. The newer version and the lower patch
    /// release are notes with no code. The older toolchain is the warning Z0407.
    pub fn to_diagnostic(&self) -> Option<Diagnostic> {
        match self {
            Notice::NewerNeedsToolchain { .. } | Notice::SameMinor { .. } => None,
            Notice::OlderToolchain { .. } => Some(
                Diagnostic::new(Code::NewerNeedsToolchain, self.to_string())
                    .hint("Nothing is in the caches for this toolchain, so zan builds the package"),
            ),
        }
    }
}

impl fmt::Display for Notice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Notice::NewerNeedsToolchain {
                name,
                rev,
                toolchain,
                have,
            } => write!(
                f,
                "{name} {rev} is newer but needs {toolchain} (you have {})",
                short(have)
            ),
            Notice::SameMinor {
                name,
                rev,
                toolchain,
                have,
            } => write!(
                f,
                "{name} has no revision for {have}; using {rev}, which was made for {}",
                short(toolchain)
            ),
            Notice::OlderToolchain {
                name,
                rev,
                toolchain,
                have,
                newest,
            } => {
                write!(
                    f,
                    "{name} has no revision for {have}; using {rev}, which needs {}",
                    short(toolchain)
                )?;
                match newest {
                    Some((newest, tc)) => write!(f, "; the newest, {newest}, needs {}", short(tc)),
                    None => Ok(()),
                }
            }
        }
    }
}

/// The revision that [`select`] chose.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Choice {
    /// The `rev` to write in the `require`: a tag or a branch.
    pub rev: String,
    /// The commit, for the manifest.
    pub commit: String,
    /// The `lean-toolchain` of the commit. `None` with
    /// [`ToolchainMatch::Ignore`], and when the commit has no
    /// `lean-toolchain`.
    pub toolchain: Option<ToolchainVer>,
    /// Why the candidate was chosen.
    pub rule: Rule,
    /// The messages to show, in order.
    pub notices: Vec<Notice>,
}

/// A tag and the toolchain at it, for an error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TagToolchain {
    /// The tag.
    pub tag: String,
    /// The `lean-toolchain` at the tag, if it has one.
    pub toolchain: Option<ToolchainVer>,
}

/// A failure of [`select`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SelectError {
    /// No revision has the toolchain.
    NoMatch {
        /// The package.
        name: String,
        /// The toolchain of the project.
        toolchain: ToolchainVer,
        /// The tags with the nearest toolchains.
        nearest: Vec<TagToolchain>,
    },
    /// Mathlib has no tag for the toolchain.
    NoMathlibTag {
        /// The toolchain of the project.
        toolchain: ToolchainVer,
        /// The nearest toolchains that have a tag.
        nearest: Vec<String>,
    },
    /// The repository has no default branch.
    NoDefaultBranch {
        /// The package.
        name: String,
        /// The repository.
        url: String,
    },
    /// The `subDir` leaves the repository.
    UnsafeSubDir {
        /// The package.
        name: String,
        /// The `subDir`.
        sub_dir: String,
        /// Why it is refused.
        refusal: Refusal,
    },
    /// The source failed.
    Source {
        /// The package.
        name: String,
        /// The failure.
        cause: SourceError,
    },
}

impl SelectError {
    /// The zan code of the error.
    pub fn code(&self) -> Code {
        match self {
            SelectError::NoMatch { .. } | SelectError::NoDefaultBranch { .. } => {
                Code::VersionNotFound
            }
            SelectError::NoMathlibTag { .. } => Code::NoMathlibTag,
            SelectError::UnsafeSubDir { .. } => Code::UnsafePackagePath,
            SelectError::Source { cause, .. } => cause.code,
        }
    }

    /// Make a diagnostic for the error.
    pub fn to_diagnostic(&self) -> Diagnostic {
        let diagnostic = Diagnostic::new(self.code(), self.to_string());
        match self {
            SelectError::NoMatch {
                toolchain, nearest, ..
            } => {
                let mut diagnostic = diagnostic;
                for t in nearest {
                    diagnostic = diagnostic.detail(match &t.toolchain {
                        Some(tc) => format!("{} needs {tc}", t.tag),
                        None => format!("{} has no lean-toolchain", t.tag),
                    });
                }
                diagnostic.hint(pin_hint(
                    toolchain,
                    nearest.iter().filter_map(|t| t.toolchain.clone()),
                ))
            }
            SelectError::NoMathlibTag { toolchain, nearest } => {
                let mut diagnostic = diagnostic;
                for tag in nearest {
                    diagnostic = diagnostic.detail(format!("Mathlib has a tag for {tag}"));
                }
                diagnostic.hint(pin_hint(
                    toolchain,
                    nearest.iter().map(|tag| ToolchainVer::parse(tag)),
                ))
            }
            SelectError::Source { cause, .. } => {
                // The headline already ends with the message of the cause.
                let hints = cause.hints.iter();
                hints.fold(diagnostic, |d, hint| d.hint(hint.clone()))
            }
            _ => diagnostic,
        }
    }
}

/// The hint when no revision has the toolchain `want`: the commands that
/// work. `nearest` goes from the oldest to the newest. The hint names the
/// newest one that is older than `want`, or else the oldest one that is
/// newer.
fn pin_hint(want: &ToolchainVer, nearest: impl Iterator<Item = ToolchainVer>) -> String {
    let (mut older, mut newer) = (None, None);
    for tc in nearest {
        if tc.zan_lt(want) {
            older = Some(tc);
        } else if want.zan_lt(&tc) && newer.is_none() {
            newer = Some(tc);
        }
    }
    match older.or(newer) {
        Some(tc) => format!(
            "Run `zan toolchain pin {}` to change the toolchain of the project, \
             or give a revision with `--rev`",
            short(&tc)
        ),
        None => "Give a revision with `--rev`".to_owned(),
    }
}

impl fmt::Display for SelectError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SelectError::NoMatch {
                name, toolchain, ..
            } => write!(f, "{name} has no revision for {toolchain}"),
            SelectError::NoMathlibTag { toolchain, .. } => {
                write!(f, "Mathlib has no tag for {toolchain}")
            }
            SelectError::NoDefaultBranch { name, url } => {
                write!(f, "{name}: the repository {url} has no default branch")
            }
            SelectError::UnsafeSubDir {
                name,
                sub_dir,
                refusal,
            } => {
                let (name, sub_dir) = (Shown(name), Shown(sub_dir));
                match refusal {
                    Refusal::Outside => {
                        write!(
                            f,
                            "{name}: `subDir` `{sub_dir}` is not inside the repository"
                        )
                    }
                    Refusal::Part { part, problem } => write!(
                        f,
                        "{name}: `subDir` `{sub_dir}`: the part `{}` {problem}",
                        Shown(part)
                    ),
                }
            }
            SelectError::Source { name, cause } => write!(f, "{name}: {cause}"),
        }
    }
}

impl std::error::Error for SelectError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            SelectError::Source { cause, .. } => Some(cause),
            _ => None,
        }
    }
}

/// Choose a revision of `wanted` for the toolchain `toolchain`.
///
/// # Errors
///
/// [`SelectError::NoMatch`] or [`SelectError::NoMathlibTag`] when no
/// candidate fits, and the failures of the source.
pub fn select(
    wanted: &Wanted<'_>,
    toolchain: &ToolchainVer,
    mode: ToolchainMatch,
    source: &mut dyn Source,
) -> Result<Choice, SelectError> {
    let lean_toolchain = toolchain_path(wanted)?;
    let refs = source
        .refs(wanted.url)
        .map_err(|cause| source_error(wanted, cause))?;
    let mut selector = Selector {
        wanted,
        want: toolchain,
        source,
        lean_toolchain,
        toolchains: BTreeMap::new(),
        seen: Vec::new(),
    };
    selector.run(&refs, mode)
}

/// The newest revision of a package, as [`newest`] gives it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Newest {
    /// The tag, or the default branch.
    pub rev: String,
    /// The commit.
    pub commit: String,
    /// `rev` is a tag.
    pub tag: bool,
    /// The `lean-toolchain` of the commit. `None` if it has none.
    pub toolchain: Option<ToolchainVer>,
}

/// The newest revision of `wanted` in zan's order (8.4.6 of the spec):
/// the first tag of [`sorted_tags`], or the tip of the default branch if
/// the remote has no tags. Rule 6 names the same revision in its warning.
///
/// # Errors
///
/// [`SelectError::NoDefaultBranch`] when the remote has no tags and no
/// default branch, [`SelectError::UnsafeSubDir`], and the failures of the
/// source.
pub fn newest(wanted: &Wanted<'_>, source: &mut dyn Source) -> Result<Newest, SelectError> {
    newest_of(wanted, source, false)
}

/// The newest release of `wanted`, as `zan upgrade mathlib` takes it: the
/// first tag of [`sorted_tags`] that is a version with no suffix, for
/// example `v4.38.0` and not `v4.39.0-rc1`. With no such tag, the result
/// is the one of [`newest`].
///
/// # Errors
///
/// The errors of [`newest`].
pub fn newest_release(wanted: &Wanted<'_>, source: &mut dyn Source) -> Result<Newest, SelectError> {
    newest_of(wanted, source, true)
}

/// A tag that is a version with no suffix.
fn is_release(r: &Ref) -> bool {
    let name = tag_name(r);
    StdVer::parse(name.strip_prefix('v').unwrap_or(name)).is_ok_and(|v| v.special.is_empty())
}

fn newest_of(
    wanted: &Wanted<'_>,
    source: &mut dyn Source,
    release: bool,
) -> Result<Newest, SelectError> {
    let path = toolchain_path(wanted)?;
    let refs = source
        .refs(wanted.url)
        .map_err(|cause| source_error(wanted, cause))?;
    let Some((rev, commit, tag)) = newest_ref(&refs, release) else {
        return Err(SelectError::NoDefaultBranch {
            name: wanted.name.to_owned(),
            url: wanted.url.to_owned(),
        });
    };
    read_newest(wanted, source, path, rev, commit, tag)
}

/// The revision that [`newest`] gives, from `refs` alone. zan does not
/// read `lean-toolchain`, so `toolchain` is `None`. Gives `None` if there
/// are no tags and no default branch.
pub fn newest_in(refs: &Refs) -> Option<Newest> {
    let (rev, commit, tag) = newest_ref(refs, false)?;
    Some(Newest {
        rev,
        commit,
        tag,
        toolchain: None,
    })
}

/// The name and the commit of the newest tag, or of the default branch if
/// there are no tags, and whether it is a tag.
fn newest_ref(refs: &Refs, release: bool) -> Option<(String, String, bool)> {
    let tags = sorted_tags(refs);
    let first = if release {
        tags.iter().find(|r| is_release(r)).or(tags.first())
    } else {
        tags.first()
    };
    if let Some(r) = first {
        return Some((tag_name(r).to_owned(), r.commit().to_owned(), true));
    }
    let (name, tip) = default_branch(refs)?;
    Some((name.to_owned(), tip.commit().to_owned(), false))
}

/// The revision `rev` of `wanted`, as `zan upgrade --to` takes it: a tag,
/// a branch or a full commit hash, with the `lean-toolchain` there. Gives
/// `None` if the remote has no ref `rev` and `rev` is not a full commit
/// hash. The resolver then says what is wrong.
///
/// # Errors
///
/// [`SelectError::UnsafeSubDir`], and the failures of the source.
pub fn at_rev(
    wanted: &Wanted<'_>,
    rev: &str,
    source: &mut dyn Source,
) -> Result<Option<Newest>, SelectError> {
    let path = toolchain_path(wanted)?;
    let refs = source
        .refs_for(wanted.url, rev)
        .map_err(|cause| source_error(wanted, cause))?;
    let (commit, tag) = match crate::git::find_ref(&refs, rev) {
        Some(r) => (r.commit().to_owned(), r.name.starts_with("refs/tags/")),
        None if rev.len() == 40 && rev.bytes().all(|b| b.is_ascii_hexdigit()) => {
            (rev.to_ascii_lowercase(), false)
        }
        None => return Ok(None),
    };
    read_newest(wanted, source, path, rev.to_owned(), commit, tag).map(Some)
}

/// The path of `lean-toolchain` in the repository of `wanted`.
fn toolchain_path(wanted: &Wanted<'_>) -> Result<String, SelectError> {
    match wanted.sub_dir {
        Some(sub) => {
            check_inside(&join("repo", sub), "repo", false).map_err(|refusal| {
                SelectError::UnsafeSubDir {
                    name: wanted.name.to_owned(),
                    sub_dir: sub.to_owned(),
                    refusal,
                }
            })?;
            Ok(normalize(&join(sub, "lean-toolchain")))
        }
        None => Ok("lean-toolchain".to_owned()),
    }
}

/// The failure `cause` of the source for `wanted`.
fn source_error(wanted: &Wanted<'_>, cause: SourceError) -> SelectError {
    SelectError::Source {
        name: wanted.name.to_owned(),
        cause,
    }
}

/// Read `lean-toolchain` at `path` in `commit`, for a [`Newest`].
fn read_newest(
    wanted: &Wanted<'_>,
    source: &mut dyn Source,
    path: String,
    rev: String,
    commit: String,
    tag: bool,
) -> Result<Newest, SelectError> {
    let at = Location::Git {
        url: wanted.url.to_owned(),
        commit: commit.clone(),
        path,
    };
    let bytes = source
        .read(&at)
        .map_err(|cause| source_error(wanted, cause))?;
    Ok(Newest {
        rev,
        commit,
        tag,
        toolchain: bytes.map(|b| ToolchainVer::from_file(&String::from_utf8_lossy(&b))),
    })
}

/// A candidate that was read, for rule 6 and the errors.
#[derive(PartialEq)]
struct Seen {
    rev: String,
    commit: String,
    toolchain: Option<ToolchainVer>,
    /// The candidate is a tag.
    tag: bool,
}

struct Selector<'w, 's> {
    wanted: &'w Wanted<'w>,
    want: &'w ToolchainVer,
    source: &'s mut dyn Source,
    /// The path of `lean-toolchain` in the repository.
    lean_toolchain: String,
    /// The toolchains of the commits that were read.
    toolchains: BTreeMap<String, Option<ToolchainVer>>,
    seen: Vec<Seen>,
}

impl Selector<'_, '_> {
    fn run(&mut self, refs: &Refs, mode: ToolchainMatch) -> Result<Choice, SelectError> {
        let branch = default_branch(refs);
        if mode == ToolchainMatch::Ignore {
            let Some((name, tip)) = branch else {
                return Err(self.no_branch());
            };
            return Ok(Choice {
                rev: name.to_owned(),
                commit: tip.commit().to_owned(),
                toolchain: None,
                rule: Rule::Unchecked,
                notices: Vec::new(),
            });
        }
        let tags = sorted_tags(refs);
        let want = self.want;
        if let Some(choice) = self.exact(want, &tags, branch)? {
            return self.finish(choice, &tags);
        }

        // Rule 5.
        if mode == ToolchainMatch::SameMinor
            && let Some(choice) = self.same_minor(&tags, branch)?
        {
            return self.finish(choice, &tags);
        }

        // Rule 6.
        if mode == ToolchainMatch::Prefer {
            let newest = match tags.first() {
                Some(r) => Some((tag_name(r), r.commit())),
                None => branch.map(|(name, tip)| (name, tip.commit())),
            };
            if let Some(choice) = self.older(newest)? {
                return Ok(choice);
            }
        }
        Err(self.no_match(&tags))
    }

    /// Rules 1 to 4: the best candidate whose toolchain is `want`.
    fn exact(
        &mut self,
        want: &ToolchainVer,
        tags: &[&Ref],
        branch: Option<(&str, &Ref)>,
    ) -> Result<Option<Choice>, SelectError> {
        let release_tag = match want {
            ToolchainVer::Release(v) => Some(format!("v{v}")),
            _ => None,
        };

        // Rule 1.
        if let Some(tag) = &release_tag
            && let Some(r) = tags.iter().find(|r| tag_name(r) == tag)
            && let Some(choice) = self.try_rev(want, tag, r.commit(), true, Rule::ReleaseTag)?
        {
            return Ok(Some(choice));
        }

        // Rule 2.
        let mut versions: Vec<&Version> = self
            .wanted
            .versions
            .iter()
            .filter(|v| {
                v.toolchain
                    .as_deref()
                    .is_some_and(|tc| ToolchainVer::from_file(tc) == *want)
            })
            .collect();
        // Newest by date. The sort is stable, so versions with the same
        // date keep the order of Reservoir. ISO dates sort as text.
        versions.sort_by(|a, b| b.date.cmp(&a.date));
        for v in versions {
            let found = match &v.tag {
                Some(tag) => tags
                    .iter()
                    .find(|r| tag_name(r) == tag)
                    .map(|r| (tag.clone(), r.commit().to_owned(), true)),
                // A version with no tag is a commit of the default branch:
                // Reservoir reads the history of the default branch. The
                // resolver cannot see the history, so it only checks that
                // the remote has the commit.
                None => match branch {
                    Some((name, _)) => self
                        .commit(&v.revision)?
                        .map(|commit| (name.to_owned(), commit, false)),
                    None => None,
                },
            };
            if let Some((rev, commit, tag)) = found
                && let Some(choice) = self.try_rev(want, &rev, &commit, tag, Rule::Reservoir)?
            {
                return Ok(Some(choice));
            }
        }

        // Rule 3.
        for r in tags
            .iter()
            .filter(|r| Some(tag_name(r)) != release_tag.as_deref())
            .take(TAGS_TO_CHECK)
        {
            if let Some(choice) =
                self.try_rev(want, tag_name(r), r.commit(), true, Rule::OtherTag)?
            {
                return Ok(Some(choice));
            }
        }

        // Rule 4.
        match branch {
            Some((name, tip)) => self.try_rev(want, name, tip.commit(), false, Rule::BranchTip),
            None => Ok(None),
        }
    }

    /// Rule 5: the best candidate for a lower patch release of the same
    /// minor version, highest patch number first. `None` for a project with
    /// a release candidate or a nightly, for Mathlib, and for a candidate
    /// that needs Mathlib.
    fn same_minor(
        &mut self,
        tags: &[&Ref],
        branch: Option<(&str, &Ref)>,
    ) -> Result<Option<Choice>, SelectError> {
        let ToolchainVer::Release(want) = self.want else {
            return Ok(None);
        };
        if self.wanted.mathlib || !want.special.is_empty() {
            return Ok(None);
        }
        // Only the patch numbers that a tag, a toolchain that was read or a
        // Reservoir version has.
        let versions = self.wanted.versions.iter();
        let lower: BTreeSet<u64> = tags
            .iter()
            .map(|r| ToolchainVer::parse(tag_name(r)))
            .chain(self.seen.iter().filter_map(|s| s.toolchain.clone()))
            .chain(versions.filter_map(|v| v.toolchain.as_deref().map(ToolchainVer::from_file)))
            .filter_map(|tc| match tc {
                ToolchainVer::Release(v)
                    if v.special.is_empty()
                        && (v.core.major, v.core.minor) == (want.core.major, want.core.minor)
                        && v.core.patch < want.core.patch =>
                {
                    Some(v.core.patch)
                }
                _ => None,
            })
            .collect();
        for patch in lower.into_iter().rev() {
            let mut release = want.clone();
            release.core.patch = patch;
            let toolchain = ToolchainVer::Release(release);
            let Some(mut choice) = self.exact(&toolchain, tags, branch)? else {
                continue;
            };
            if self.needs_mathlib(&choice.commit)? {
                return Ok(None);
            }
            choice.rule = Rule::SameMinor;
            choice.notices.push(Notice::SameMinor {
                name: self.wanted.name.to_owned(),
                rev: choice.rev.clone(),
                toolchain,
                have: self.want.clone(),
            });
            return Ok(Some(choice));
        }
        Ok(None)
    }

    /// Whether the manifest of the package at `commit` has Mathlib. A
    /// package with no manifest, or with one that zan cannot read, does not
    /// need it.
    fn needs_mathlib(&mut self, commit: &str) -> Result<bool, SelectError> {
        let file = match self.wanted.sub_dir {
            Some(sub) => normalize(&join(sub, zan_manifest::DEFAULT_MANIFEST_FILE)),
            None => zan_manifest::DEFAULT_MANIFEST_FILE.to_owned(),
        };
        let bytes = self.read(commit, file)?;
        Ok(bytes
            .and_then(|b| zan_manifest::parse(&b).ok())
            .is_some_and(|m| {
                m.packages
                    .iter()
                    .any(|p| p.name.to_string_unescaped().eq_ignore_ascii_case("mathlib"))
            }))
    }

    /// The candidate, if its toolchain is `want`.
    fn try_rev(
        &mut self,
        want: &ToolchainVer,
        rev: &str,
        commit: &str,
        tag: bool,
        rule: Rule,
    ) -> Result<Option<Choice>, SelectError> {
        let toolchain = self.toolchain_at(commit)?;
        let seen = Seen {
            rev: rev.to_owned(),
            commit: commit.to_owned(),
            toolchain: toolchain.clone(),
            tag,
        };
        // Rule 5 tries a candidate for each patch release.
        if !self.seen.contains(&seen) {
            self.seen.push(seen);
        }
        Ok((toolchain.as_ref() == Some(want)).then(|| Choice {
            rev: rev.to_owned(),
            commit: commit.to_owned(),
            toolchain,
            rule,
            notices: Vec::new(),
        }))
    }

    /// Rule 6: the candidate with the newest toolchain that is older than
    /// the toolchain of the project, in zan's order. With two such
    /// candidates, the one that was read first wins. The warning names
    /// `newest`, the newest revision and its commit.
    fn older(&mut self, newest: Option<(&str, &str)>) -> Result<Option<Choice>, SelectError> {
        let mut best: Option<(&Seen, &ToolchainVer)> = None;
        for seen in &self.seen {
            let Some(tc) = &seen.toolchain else { continue };
            if tc.zan_lt(self.want) && best.is_none_or(|(_, b)| b.zan_lt(tc)) {
                best = Some((seen, tc));
            }
        }
        let Some((seen, tc)) = best else {
            return Ok(None);
        };
        let (rev, commit, tc) = (seen.rev.clone(), seen.commit.clone(), tc.clone());
        let newest = match newest {
            Some((newest, at)) if newest != rev => self
                .toolchain_at(at)?
                .map(|newest_tc| (newest.to_owned(), newest_tc)),
            _ => None,
        };
        Ok(Some(Choice {
            rev: rev.clone(),
            commit,
            toolchain: Some(tc.clone()),
            rule: Rule::Older,
            notices: vec![Notice::OlderToolchain {
                name: self.wanted.name.to_owned(),
                rev,
                toolchain: tc,
                have: self.want.clone(),
                newest,
            }],
        }))
    }

    /// Add the note about a newer version: the newest tag, if it needs a
    /// newer toolchain of the same kind.
    fn finish(&mut self, mut choice: Choice, tags: &[&Ref]) -> Result<Choice, SelectError> {
        if let Some(newest) = tags.first()
            && tag_name(newest) != choice.rev
            && let Some(tc) = self.toolchain_at(newest.commit())?
            && self.want.zan_lt(&tc)
        {
            choice.notices.push(Notice::NewerNeedsToolchain {
                name: self.wanted.name.to_owned(),
                rev: tag_name(newest).to_owned(),
                toolchain: tc,
                have: self.want.clone(),
            });
        }
        Ok(choice)
    }

    fn commit(&mut self, oid: &str) -> Result<Option<String>, SelectError> {
        self.source
            .commit(self.wanted.url, oid)
            .map_err(|cause| SelectError::Source {
                name: self.wanted.name.to_owned(),
                cause,
            })
    }

    fn toolchain_at(&mut self, commit: &str) -> Result<Option<ToolchainVer>, SelectError> {
        if let Some(tc) = self.toolchains.get(commit) {
            return Ok(tc.clone());
        }
        let bytes = self.read(commit, self.lean_toolchain.clone())?;
        let tc = bytes.map(|b| ToolchainVer::from_file(&String::from_utf8_lossy(&b)));
        self.toolchains.insert(commit.to_owned(), tc.clone());
        Ok(tc)
    }

    /// The bytes of the file `path` of the repository at `commit`.
    fn read(&mut self, commit: &str, path: String) -> Result<Option<Vec<u8>>, SelectError> {
        let at = Location::Git {
            url: self.wanted.url.to_owned(),
            commit: commit.to_owned(),
            path,
        };
        self.source.read(&at).map_err(|cause| SelectError::Source {
            name: self.wanted.name.to_owned(),
            cause,
        })
    }

    fn no_branch(&self) -> SelectError {
        SelectError::NoDefaultBranch {
            name: self.wanted.name.to_owned(),
            url: self.wanted.url.to_owned(),
        }
    }

    /// Z0404 with the tags whose toolchains are nearest, or Z0406 for
    /// Mathlib with the nearest toolchains that have a tag.
    fn no_match(&self, tags: &[&Ref]) -> SelectError {
        if self.wanted.mathlib {
            let toolchains: Vec<ToolchainVer> = tags
                .iter()
                .map(|r| ToolchainVer::parse(tag_name(r)))
                .collect();
            return SelectError::NoMathlibTag {
                toolchain: self.want.clone(),
                nearest: nearest(self.want, toolchains.iter().map(|tc| (tc, tc)))
                    .into_iter()
                    .map(short)
                    .collect(),
            };
        }
        let tagged = self.seen.iter().filter(|s| s.tag);
        let mut found: Vec<TagToolchain> = nearest(
            self.want,
            tagged
                .clone()
                .filter_map(|s| Some((s, s.toolchain.as_ref()?))),
        )
        .into_iter()
        .map(|s| TagToolchain {
            tag: s.rev.clone(),
            toolchain: s.toolchain.clone(),
        })
        .collect();
        if found.is_empty() {
            found = tagged
                .take(NEAREST)
                .map(|s| TagToolchain {
                    tag: s.rev.clone(),
                    toolchain: s.toolchain.clone(),
                })
                .collect();
        }
        SelectError::NoMatch {
            name: self.wanted.name.to_owned(),
            toolchain: self.want.clone(),
            nearest: found,
        }
    }
}

/// The items whose toolchains are nearest to `want` in zan's order: up to
/// [`NEAREST`] older ones and [`NEAREST`] newer ones, from the oldest to
/// the newest. Toolchains of another kind are left out.
fn nearest<'a, T: Copy>(
    want: &ToolchainVer,
    items: impl Iterator<Item = (T, &'a ToolchainVer)>,
) -> Vec<T> {
    let mut older: Vec<(T, &ToolchainVer)> = Vec::new();
    let mut newer: Vec<(T, &ToolchainVer)> = Vec::new();
    for (item, tc) in items {
        if tc.zan_lt(want) {
            older.push((item, tc));
        } else if want.zan_lt(tc) {
            newer.push((item, tc));
        }
    }
    let zan = |a: &ToolchainVer, b: &ToolchainVer| {
        if a.zan_lt(b) {
            std::cmp::Ordering::Less
        } else if b.zan_lt(a) {
            std::cmp::Ordering::Greater
        } else {
            std::cmp::Ordering::Equal
        }
    };
    older.sort_by(|a, b| zan(b.1, a.1));
    newer.sort_by(|a, b| zan(a.1, b.1));
    older.dedup_by(|a, b| a.1 == b.1);
    newer.dedup_by(|a, b| a.1 == b.1);
    let mut out: Vec<T> = older.into_iter().take(NEAREST).map(|(i, _)| i).collect();
    out.reverse();
    out.extend(newer.into_iter().take(NEAREST).map(|(i, _)| i));
    out
}

/// The default branch and its tip, from `HEAD` of the remote.
fn default_branch(refs: &Refs) -> Option<(&str, &Ref)> {
    let head = refs.head.as_deref()?;
    let name = head.strip_prefix("refs/heads/")?;
    Some((name, refs.get(head)?))
}

/// The name of a tag ref, with no `refs/tags/`.
fn tag_name(r: &Ref) -> &str {
    r.name.strip_prefix("refs/tags/").unwrap_or(&r.name)
}

/// The tags of the remote, newest first in zan's order: tags that are
/// versions (with or without a `v`) by [`StdVer::zan_cmp`], then the other
/// tags by name, last name first.
pub fn sorted_tags(refs: &Refs) -> Vec<&Ref> {
    let mut tags: Vec<(&Ref, Option<StdVer>)> = refs
        .refs
        .iter()
        .filter(|r| r.name.starts_with("refs/tags/"))
        .map(|r| {
            let name = tag_name(r);
            let ver = StdVer::parse(name.strip_prefix('v').unwrap_or(name)).ok();
            (r, ver)
        })
        .collect();
    tags.sort_by(|(a, va), (b, vb)| match (va, vb) {
        (Some(va), Some(vb)) => vb.zan_cmp(va).then_with(|| b.name.cmp(&a.name)),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => b.name.cmp(&a.name),
    });
    tags.into_iter().map(|(r, _)| r).collect()
}

/// The short name of a toolchain, for example `v4.37.1`.
pub(crate) fn short(toolchain: &ToolchainVer) -> String {
    let text = toolchain.to_string();
    match text.split_once(':') {
        Some((_, tag)) => tag.to_owned(),
        None => text,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tag(name: &str) -> Ref {
        Ref {
            name: format!("refs/tags/{name}"),
            oid: name.to_owned(),
            peeled: None,
        }
    }

    #[test]
    fn tag_order() {
        let refs = Refs {
            head: None,
            refs: [
                "v4.40.0-rc2",
                "nightly",
                "v4.40.0-rc10",
                "v4.9.0",
                "4.39.0",
                "alpha",
            ]
            .into_iter()
            .map(tag)
            .chain([Ref {
                name: "refs/heads/main".to_owned(),
                oid: "x".to_owned(),
                peeled: None,
            }])
            .collect(),
        };
        let names: Vec<&str> = sorted_tags(&refs).into_iter().map(tag_name).collect();
        assert_eq!(
            names,
            [
                "v4.40.0-rc10",
                "v4.40.0-rc2",
                "4.39.0",
                "v4.9.0",
                "nightly",
                "alpha"
            ]
        );
    }

    #[test]
    fn nearest_toolchains() {
        let t = |s: &str| ToolchainVer::parse(s);
        let all: Vec<ToolchainVer> = [
            "v4.30.0",
            "v4.31.0",
            "v4.32.0",
            "v4.33.0",
            "v4.35.0",
            "v4.36.0",
            "v4.37.0",
            "v4.38.0",
            "nightly-2026-01-01",
        ]
        .into_iter()
        .map(t)
        .collect();
        let found: Vec<String> = nearest(&t("v4.34.0"), all.iter().map(|tc| (tc, tc)))
            .into_iter()
            .map(short)
            .collect();
        assert_eq!(
            found,
            [
                "v4.31.0", "v4.32.0", "v4.33.0", "v4.35.0", "v4.36.0", "v4.37.0"
            ]
        );
    }
}
