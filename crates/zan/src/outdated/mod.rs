//! `zan outdated`: for each package of the manifest, the revision that
//! the toolchain of the project can take and the newest revision.
//!
//! The `Compatible` column is the choice of `zan add` (8.4.4 of the
//! spec). A revision that was made for a lower patch release of the
//! toolchain shows that release. The `Latest` column is the newest tag in zan's
//! order, or the tip of the default branch if there are no tags. zan
//! asks each remote at the same time, up to [`JOBS`] at once, and
//! Reservoir at the same time as the remote. It reads `lean-toolchain`
//! through a [`Peek`](zan_git::Peek), which fetches no history. The store
//! saves each `lean-toolchain` that zan read, so a later run fetches only
//! the commits that are new. zan writes nothing in the workspace. Each peek is a temporary
//! repository in the store, and zan removes it at the end.
//!
//! With `--offline`, zan uses the saved refs and the commits that the
//! store has. A cell that needs other data is `?`.

mod source;

use std::collections::BTreeSet;
use std::io::{self, Write};
use std::path::Path;
use std::process::ExitCode;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::Instant;

use serde_json::{Value, json};
use zan_cli::args::GlobalArgs;
use zan_errors::{Code, Diagnostic, Exit};
use zan_git::GitStore;
use zan_manifest::PackageEntry;
use zan_output::{Event, Mode, format};
use zan_reservoir::Reservoir;
use zan_resolver::origin::Origin;
use zan_resolver::select::{
    Choice, Newest, Rule, SelectError, ToolchainMatch, Wanted, newest, newest_in, select,
};
use zan_resolver::{Refs, Source, SourceError};
use zan_version::lake::ToolchainVer;

use crate::Output;
use crate::graph::{Graph, short_toolchain};
use crate::screen::{Fit, clean};
use crate::update::{git_error, remote, reservoir_error, source_diagnostic, with_session};
use source::PeekSource;

/// The most remotes that zan asks at the same time.
const JOBS: usize = 8;

/// `zan outdated`.
pub(crate) fn run(global: &GlobalArgs, out: &Output) -> ExitCode {
    out.finish(outdated(global, out))
}

fn outdated(global: &GlobalArgs, out: &Output) -> Result<(), Diagnostic> {
    with_session(global, out, |session| {
        let graph = Graph::read(session.found)?;
        let active = session.active()?;
        let have = ToolchainVer::parse(&active.name.to_string());
        let rows = rows(&graph);
        let url_map = session.url_map;
        let url_of = |row: &Row| {
            url_map
                .get(&row.entry.name)
                .cloned()
                .unwrap_or_else(|| row.url().to_owned())
        };
        // The URLs that the user wrote can be paths on the disk: the
        // `require`s of the root and `LAKE_PKG_URL_MAP`.
        let mut user_urls: BTreeSet<String> = url_map.values().cloned().collect();
        user_urls.extend(rows.iter().filter(|r| !r.entry.inherited).map(url_of));
        let reservoir = session.reservoir();
        let ws = session.ws().to_owned();
        let start = Instant::now();
        let checked = if rows.iter().any(|r| matches!(r.kind, Kind::Git(_))) {
            let repos = session.git.repos().map_err(|e| e.to_diagnostic())?;
            let ask = Ask {
                ws: &ws,
                user_urls: &user_urls,
                repos,
                reservoir,
                have: &have,
            };
            check_all(&rows, &ask, url_of)
        } else {
            rows.iter().map(|_| Checked::default()).collect()
        };
        for (row, answer) in rows.iter().zip(&checked) {
            session.git.note_saved(&url_of(row), answer.saved);
        }
        let report = Report {
            have: &have,
            rows: &rows,
            checked: &checked,
        };
        report.show(out, start.elapsed())
    })
}

/// A package of the manifest.
struct Row {
    entry: PackageEntry,
    /// The name as Lake prints it, with no control characters.
    shown: String,
    /// The package whose pin the manifest has, for an inherited package,
    /// if zan knows it.
    parent: Option<String>,
    kind: Kind,
}

/// What `zan outdated` checks for a package.
enum Kind {
    /// A Git package.
    Git(GitRow),
    /// A path package. zan does not check it.
    Path,
}

/// The fields of a Git entry.
struct GitRow {
    url: String,
    sub_dir: Option<String>,
    rev: String,
    input_rev: Option<String>,
}

impl Row {
    /// The URL of the manifest, or an empty text for a path package.
    fn url(&self) -> &str {
        match &self.kind {
            Kind::Git(git) => &git.url,
            Kind::Path => "",
        }
    }
}

/// The rows of the packages of `graph`, in the order of the manifest.
fn rows(graph: &Graph) -> Vec<Row> {
    graph
        .packages
        .iter()
        .map(|p| {
            let parent = match graph.pin_owner(&p.entry.name) {
                Some(Origin::Manifest(owner) | Origin::Require(owner)) if owner != graph.root => {
                    Some(clean(&owner.to_string_unescaped()))
                }
                _ => None,
            };
            let kind = match &p.entry.source {
                zan_manifest::Source::Git {
                    url,
                    rev,
                    input_rev,
                    sub_dir,
                } => Kind::Git(GitRow {
                    url: url.clone(),
                    sub_dir: sub_dir.clone(),
                    rev: rev.clone(),
                    input_rev: input_rev.clone(),
                }),
                zan_manifest::Source::Path { .. } => Kind::Path,
            };
            Row {
                entry: p.entry.clone(),
                shown: p.shown(),
                parent,
                kind,
            }
        })
        .collect()
}

/// What the checks share.
struct Ask<'a> {
    ws: &'a Path,
    user_urls: &'a BTreeSet<String>,
    repos: &'a GitStore,
    reservoir: &'a Reservoir<'a>,
    have: &'a ToolchainVer,
}

/// The answer of the remote for one package.
#[derive(Default)]
struct Checked {
    /// The tag of the current revision, if `inputRev` is a tag at it.
    current_tag: Option<String>,
    /// The choice for the toolchain, or `None` if no revision fits.
    compatible: Option<Choice>,
    /// The newest revision.
    latest: Option<Newest>,
    /// The tags of the remote, to tell a tag from a branch.
    tags: BTreeSet<String>,
    /// Why zan has no answer. Offline, zan can know `latest` and not the
    /// other answers.
    error: Option<Diagnostic>,
    /// The time of the refs, if they are saved refs.
    saved: Option<u64>,
    /// The bytes of the packs that the fetches got. The ref lists and
    /// the Reservoir answers are not in this number.
    bytes: u64,
}

/// Check the Git rows, [`JOBS`] at a time. `url_of` gives the URL that
/// Lake uses, after `LAKE_PKG_URL_MAP`.
fn check_all(rows: &[Row], ask: &Ask<'_>, url_of: impl Fn(&Row) -> String + Sync) -> Vec<Checked> {
    let next = AtomicUsize::new(0);
    let jobs = rows.len().clamp(1, JOBS);
    let mut done: Vec<(usize, Checked)> = thread::scope(|scope| {
        let workers: Vec<_> = (0..jobs)
            .map(|_| {
                scope.spawn(|| {
                    let mut mine = Vec::new();
                    loop {
                        let i = next.fetch_add(1, Ordering::Relaxed);
                        let Some(row) = rows.get(i) else { break };
                        let checked = match &row.kind {
                            Kind::Git(git) => check(row, git, &url_of(row), ask),
                            Kind::Path => Checked::default(),
                        };
                        mine.push((i, checked));
                    }
                    mine
                })
            })
            .collect();
        workers
            .into_iter()
            .flat_map(|w| w.join().unwrap_or_else(|p| std::panic::resume_unwind(p)))
            .collect()
    });
    done.sort_by_key(|(i, _)| *i);
    done.into_iter().map(|(_, c)| c).collect()
}

/// Ask the remote of one Git package.
fn check(row: &Row, git: &GitRow, url: &str, ask: &Ask<'_>) -> Checked {
    let prefix = format!("{}: ", row.shown);
    let failed = |e: &zan_git::Error| Checked {
        error: Some(source_diagnostic(&prefix, &git_error(e))),
        ..Checked::default()
    };
    let remote = match remote(ask.ws, url, ask.user_urls) {
        Ok(remote) => remote,
        Err(e) => return failed(&e),
    };
    let peek = match ask.repos.peek(&remote) {
        Ok(peek) => peek,
        Err(e) => return failed(&e),
    };
    let mut source = PeekSource::new(peek, ask.reservoir, ask.have);
    let mut checked = Checked::default();
    if let Err(e) = ask_remote(row, git, url, ask, &mut source, &mut checked) {
        checked.compatible = None;
        checked.latest = None;
        checked.error = Some(e);
    }
    checked.saved = source.saved();
    checked.bytes = source.pack_bytes();
    checked
}

/// Fill `checked` with the answers of `source` for one Git package.
fn ask_remote(
    row: &Row,
    git: &GitRow,
    url: &str,
    ask: &Ask<'_>,
    source: &mut PeekSource<'_, '_>,
    checked: &mut Checked,
) -> Result<(), Diagnostic> {
    let named = |e: SourceError| source_diagnostic(&format!("{}: ", row.shown), &e);
    let name = row.entry.name.to_string_unescaped();
    // zan asks Reservoir while git asks the remote. Both answers can
    // change at each time, so zan asks both each time.
    let scope = &row.entry.scope;
    let (refs, versions) = thread::scope(|threads| {
        let versions = (!scope.is_empty()).then(|| {
            threads.spawn(|| {
                ask.reservoir
                    .versions(scope, &name)
                    .map_err(|e| reservoir_error(&e))
            })
        });
        let refs = source.refs(url);
        let versions = versions.map(|v| v.join().unwrap_or_else(|p| std::panic::resume_unwind(p)));
        (refs, versions)
    });
    let refs = refs.map_err(named)?;
    checked.tags = tag_names(&refs);
    checked.current_tag = git.input_rev.clone().filter(|t| {
        refs.get(&format!("refs/tags/{t}"))
            .is_some_and(|r| r.commit() == git.rev)
    });
    let versions = match versions {
        None => Vec::new(),
        Some(versions) => versions.map_err(named).or_else(|e| offline(checked, e))?,
    };
    let wanted = Wanted {
        name: &row.shown,
        url,
        sub_dir: git.sub_dir.as_deref(),
        versions: &versions,
        mathlib: name.eq_ignore_ascii_case("mathlib"),
    };
    // With no answer of Reservoir, the choice could be a wrong one.
    if checked.error.is_none() {
        checked.compatible = match select(&wanted, ask.have, ToolchainMatch::default(), source) {
            Ok(choice) => Some(choice),
            Err(SelectError::NoMatch { .. } | SelectError::NoMathlibTag { .. }) => None,
            Err(e) => offline(checked, e.to_diagnostic())?,
        };
    }
    checked.latest = match newest(&wanted, source) {
        Ok(newest) => Some(newest),
        Err(e) => {
            offline::<()>(checked, e.to_diagnostic())?;
            newest_in(&refs)
        }
    };
    Ok(())
}

/// Go on with no answer if `e` says that offline mode is on and the store
/// does not have the data. `checked` keeps the first such error.
fn offline<T: Default>(checked: &mut Checked, e: Diagnostic) -> Result<T, Diagnostic> {
    if e.code() != Code::OfflineMissing {
        return Err(e);
    }
    checked.error.get_or_insert(e);
    Ok(T::default())
}

/// The names of the tags of the remote.
fn tag_names(refs: &Refs) -> BTreeSet<String> {
    refs.refs
        .iter()
        .filter_map(|r| r.name.strip_prefix("refs/tags/"))
        .map(str::to_owned)
        .collect()
}

/// The rows and their answers, to show.
struct Report<'a> {
    have: &'a ToolchainVer,
    rows: &'a [Row],
    checked: &'a [Checked],
}

impl Report<'_> {
    /// Write the table or the JSON, then the errors and the summary. If
    /// no Git row has an answer, the first error is the error of the
    /// command.
    fn show(&self, out: &Output, took: std::time::Duration) -> Result<(), Diagnostic> {
        let git_rows = self
            .rows
            .iter()
            .filter(|r| matches!(r.kind, Kind::Git(_)))
            .count();
        let mut errors: Vec<&Diagnostic> = Vec::new();
        let no_answer = || self.checked.iter().filter(|c| c.latest.is_none());
        for e in no_answer().filter_map(|c| c.error.as_ref()) {
            if !errors.iter().any(|seen| seen.message() == e.message()) {
                errors.push(e);
            }
        }
        let failed = no_answer().filter(|c| c.error.is_some()).count();
        let bytes: u64 = self.checked.iter().map(|c| c.bytes).sum();
        if git_rows > 0 && failed == git_rows {
            let (first, rest) = errors.split_first().expect("each failed row has an error");
            for e in rest {
                out.warn_diagnostic(e);
            }
            return Err((*first).clone());
        }
        if out.mode() == Mode::Json {
            let event = Event::new("result", out.elapsed_ms())
                .field("ok", true)
                .field("exit_code", Exit::Success.code())
                .field("elapsed_ms", out.elapsed_ms())
                .field(
                    "summary",
                    json!({
                        "packages": self.rows.len(),
                        "checked": git_rows - failed,
                        "failed": failed,
                        "pack_bytes": bytes,
                    }),
                )
                .field("data", self.json());
            out.event(&event);
            return Ok(());
        }
        let mut text = String::new();
        for line in Fit::stdout().table(&self.table()) {
            text.push_str(&line);
            text.push('\n');
        }
        let _ = io::stdout().lock().write_all(text.as_bytes());
        for e in errors {
            out.warn_diagnostic(e);
        }
        if let Some(warning) = self.not_known() {
            out.warn_diagnostic(&warning);
        }
        out.summary(&format!(
            "Checked {} in {}",
            format::count(
                u64::try_from(git_rows - failed).unwrap_or(u64::MAX),
                "package",
                "packages"
            ),
            format::duration(took),
        ));
        Ok(())
    }

    /// The warning for the packages with only a part of the answers,
    /// because offline mode is on.
    fn not_known(&self) -> Option<Diagnostic> {
        let names: Vec<&str> = self
            .rows
            .iter()
            .zip(self.checked)
            .filter(|(_, c)| c.error.is_some() && c.latest.is_some())
            .map(|(row, _)| row.shown.as_str())
            .collect();
        if names.is_empty() {
            return None;
        }
        let message = format!(
            "offline mode is on, and the store does not have all data of {}",
            names.join(", ")
        );
        Some(
            Diagnostic::new(Code::OfflineMissing, message)
                .hint("Run `zan outdated` without --offline to replace each `?`"),
        )
    }

    /// The cells of the table, with the header first.
    fn table(&self) -> Vec<Vec<String>> {
        let mut table = vec![vec![
            "Package".to_owned(),
            "Current".to_owned(),
            format!("Compatible ({})", short_toolchain(&self.have.to_string())),
            "Latest".to_owned(),
            "Latest needs".to_owned(),
        ]];
        for (row, checked) in self.rows.iter().zip(self.checked) {
            let Kind::Git(git) = &row.kind else {
                let dash = "-".to_owned();
                table.push(vec![
                    row.shown.clone(),
                    "path".to_owned(),
                    dash.clone(),
                    dash.clone(),
                    dash,
                ]);
                continue;
            };
            let current = current_cell(row, git, checked);
            // With an error, an answer that is not there is not known.
            let or_unknown = |none: &str| match checked.error {
                Some(_) => "?".to_owned(),
                None => none.to_owned(),
            };
            let compatible = checked.compatible.as_ref().map_or_else(
                || or_unknown("none"),
                |c| {
                    let cell = rev_cell(&c.rev, &c.commit, checked.tags.contains(&c.rev));
                    match (c.rule, &c.toolchain) {
                        (Rule::SameMinor, Some(tc)) => {
                            format!("{cell} (for {})", short_toolchain(&tc.to_string()))
                        }
                        _ => cell,
                    }
                },
            );
            let (latest, needs) = match &checked.latest {
                Some(n) => {
                    let mut cell = rev_cell(&n.rev, &n.commit, n.tag);
                    if n.tag && checked.current_tag.is_none() {
                        cell = format!("{cell} ({})", short_sha(&n.commit));
                    }
                    let needs = n.toolchain.as_ref().map_or_else(
                        || or_unknown("no lean-toolchain"),
                        |t| clean(&t.to_string()),
                    );
                    (cell, needs)
                }
                None => ("?".to_owned(), "?".to_owned()),
            };
            table.push(vec![row.shown.clone(), current, compatible, latest, needs]);
        }
        table
    }

    /// The `data` of the JSON result.
    fn json(&self) -> Value {
        let packages: Vec<Value> = self
            .rows
            .iter()
            .zip(self.checked)
            .map(|(row, checked)| {
                let Kind::Git(git) = &row.kind else {
                    return json!({
                        "name": row.entry.name.to_string_unescaped(),
                        "kind": "path",
                        "inherited": row.entry.inherited,
                    });
                };
                json!({
                    "name": row.entry.name.to_string_unescaped(),
                    "kind": "git",
                    "url": zan_git::redact(&git.url),
                    "inherited": row.entry.inherited,
                    "parent": row.parent,
                    "current": {
                        "rev": checked.current_tag,
                        "commit": git.rev,
                        "input_rev": git.input_rev,
                    },
                    "compatible": checked.compatible.as_ref().map(|c| json!({
                        "rev": c.rev,
                        "commit": c.commit,
                        "tag": checked.tags.contains(&c.rev),
                        "rule": rule_name(c.rule),
                        "toolchain": c.toolchain.as_ref().map(ToString::to_string),
                    })),
                    "latest": checked.latest.as_ref().map(|n| json!({
                        "rev": n.rev,
                        "commit": n.commit,
                        "tag": n.tag,
                        "toolchain": n.toolchain.as_ref().map(ToString::to_string),
                    })),
                    "error": checked.error.as_ref().map(|e| json!({
                        "code": e.code().as_str(),
                        "message": e.message(),
                    })),
                })
            })
            .collect();
        json!({
            "toolchain": self.have.to_string(),
            "packages": packages,
        })
    }
}

/// The `Current` cell: the tag of the manifest, or the short commit. A
/// package that the root requires shows the commit after its tag. An
/// inherited package shows the package whose pin it has.
fn current_cell(row: &Row, git: &GitRow, checked: &Checked) -> String {
    let sha = short_sha(&git.rev);
    let label = checked
        .current_tag
        .as_deref()
        .map_or_else(|| sha.clone(), clean);
    if row.entry.inherited {
        let parent = row.parent.as_deref().unwrap_or("inherited");
        format!("{label}  ({parent})")
    } else if checked.current_tag.is_some() {
        format!("{label}  ({sha})")
    } else {
        label
    }
}

/// A tag, or the short commit for a branch.
fn rev_cell(rev: &str, commit: &str, tag: bool) -> String {
    if tag { clean(rev) } else { short_sha(commit) }
}

/// The first 7 characters of a commit.
fn short_sha(commit: &str) -> String {
    clean(commit).chars().take(7).collect()
}

/// The name of a rule in the JSON.
fn rule_name(rule: Rule) -> &'static str {
    match rule {
        Rule::ReleaseTag => "release-tag",
        Rule::Reservoir => "reservoir",
        Rule::OtherTag => "other-tag",
        Rule::BranchTip => "branch-tip",
        Rule::SameMinor => "same-minor",
        Rule::Older => "older",
        Rule::Unchecked => "unchecked",
    }
}
