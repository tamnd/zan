//! `zan publish`: check that the project is ready, build it, run its tests,
//! and push the tag of its version.
//!
//! Lean packages have no server for uploads. A version is a Git tag, and
//! Reservoir finds the tags of the packages on GitHub by itself. So zan
//! makes sure that the tag is good: all is committed and pushed, the
//! manifest matches the lakefile, and the commit builds. zan changes
//! nothing before the question at the end.
//!
//! Lake reads the lakefile (`lake reservoir-config`), so this works for a
//! `lakefile.lean` too, and zan sees the package as Reservoir does.

use std::io::{self, BufRead as _, IsTerminal as _, Write as _};
use std::path::Path;
use std::process::{Command, ExitCode, Output as Done, Stdio};

use serde_json::Value;
use zan_cli::args::{BuildArgs, EngineArgs, GlobalArgs, PublishArgs, TestArgs};
use zan_errors::{Code, Diagnostic, Exit};
use zan_manifest::{DEFAULT_MANIFEST_FILE, Source};
use zan_output::{Event, Mode, format};
use zan_store::Store;

use crate::toolchain::Context;
use crate::{Output, build, drivers, gate, proxy};

/// The largest number of files that a message names.
const SHOWN: usize = 5;

/// `zan publish`.
pub(crate) fn run(args: &PublishArgs, global: &GlobalArgs, out: &Output) -> ExitCode {
    publish(args, global, out).unwrap_or_else(|diagnostic| out.finish(Err(diagnostic)))
}

fn publish(args: &PublishArgs, global: &GlobalArgs, out: &Output) -> Result<ExitCode, Diagnostic> {
    if global.offline {
        return Err(Diagnostic::new(
            Code::OfflineMissing,
            "zan publish reads and pushes tags, and --offline does not allow it",
        )
        .hint("Run the same command without --offline"));
    }
    let can_ask =
        out.mode() != Mode::Json && io::stdin().is_terminal() && io::stderr().is_terminal();
    if !can_ask && !args.yes && !args.dry_run {
        return Ok(out.error(
            "zan cannot ask you before it pushes the tag. Add `--yes` to confirm it, or `--dry-run`",
            Exit::Usage,
        ));
    }
    let cx = Context::new(global)?;
    let root = zan_workspace::find_root(&cx.cwd, global.project.as_deref())
        .map_err(|e| e.to_diagnostic())?
        .dir;
    // What zan builds must be what it tags.
    let global = &GlobalArgs {
        locked: true,
        ..global.clone()
    };
    let repo = Repo::open(&root, args.remote.as_deref())?;
    proxy::install_active(global)?;
    let package = Package::read(&root, global)?;
    let refs = repo.refs(&package.tag())?;
    if refs.tag.as_ref() == Some(&repo.commit) {
        out.summary(&format!(
            "`{}` {} is published already: `{}` has the tag `{}`",
            package.name,
            package.version,
            repo.remote,
            package.tag()
        ));
        report(&package, &repo, args.dry_run, false, out);
        return Ok(ExitCode::SUCCESS);
    }
    let problems = problems(&package, &repo, &refs, global, out)?;
    if !problems.is_empty() {
        return Err(not_ready(&package, problems));
    }
    advise(&package, &repo, out);
    if !args.no_verify {
        let code = verify(global, out);
        // The data of the build and the tests is not that of this command.
        out.data(Value::Null);
        let code = code?;
        if code != ExitCode::SUCCESS {
            out.note("zan published nothing");
            return Ok(code);
        }
        repo.unchanged(&package)?;
    }
    release(args, &package, &repo, (&cx, global), out)
}

/// Push the tag of a package that is ready, or only say so.
fn release(
    args: &PublishArgs,
    package: &Package,
    repo: &Repo<'_>,
    (cx, global): (&Context, &GlobalArgs),
    out: &Output,
) -> Result<ExitCode, Diagnostic> {
    if args.dry_run {
        out.summary(&format!(
            "`{}` {} is ready: `zan publish` pushes the tag `{}` to `{}`",
            package.name,
            package.version,
            package.tag(),
            repo.remote
        ));
        report(package, repo, true, false, out);
        return Ok(ExitCode::SUCCESS);
    }
    if !args.yes && !confirm(package, repo) {
        out.note("zan published nothing");
        return Ok(Exit::Failure.into());
    }
    push(package, repo, global)?;
    out.summary(&format!(
        "Published `{}` {}: pushed the tag `{}` to `{}`",
        package.name,
        package.version,
        package.tag(),
        repo.remote
    ));
    if package.index
        && let Some(owner) = repo.owner()
    {
        out.note(&reservoir(package, &owner, cx, global));
    }
    report(package, repo, false, true, out);
    Ok(ExitCode::SUCCESS)
}

/// The event of the end.
fn report(package: &Package, repo: &Repo<'_>, dry_run: bool, pushed: bool, out: &Output) {
    out.done(
        &Event::new("publish", out.elapsed_ms())
            .field("package", package.name.as_str())
            .field("version", package.version.as_str())
            .field("tag", package.tag())
            .field("commit", repo.commit.as_str())
            .field("remote", repo.remote.as_str())
            .field("dry_run", dry_run)
            .field("pushed", pushed),
    );
}

/// What Reservoir reads of the package.
#[derive(Debug)]
struct Package {
    name: String,
    version: String,
    /// The package has a license file.
    license: bool,
    /// The lakefile does not say `reservoir = false`.
    index: bool,
}

impl Package {
    /// Ask the Lake of the toolchain.
    fn read(root: &Path, global: &GlobalArgs) -> Result<Self, Diagnostic> {
        let words = ["reservoir-config"];
        let done = lake(root, &words, global)?;
        if !done.status.success() {
            return Err(
                Diagnostic::new(Code::LakefileEval, "Lake cannot read the lakefile")
                    .cause(text(&done.stderr)),
            );
        }
        Self::parse(&done.stdout).ok_or_else(|| {
            Diagnostic::new(
                Code::ToolOutput,
                "zan cannot read the output of `lake reservoir-config`",
            )
        })
    }

    fn parse(json: &[u8]) -> Option<Self> {
        let value: Value = serde_json::from_slice(json).ok()?;
        let files = value.get("licenseFiles").and_then(Value::as_array);
        Some(Self {
            // Lake writes a name such as `my-tool` as `«my-tool»`.
            name: value.get("name")?.as_str()?.replace(['«', '»'], ""),
            version: value.get("version")?.as_str()?.to_owned(),
            license: files.is_some_and(|list| !list.is_empty()),
            index: value.get("doIndex").and_then(Value::as_bool) != Some(false),
        })
    }

    /// The tag of the version, in the form that Lake and Reservoir look
    /// for.
    fn tag(&self) -> String {
        format!("v{}", self.version)
    }

    /// Lake gives `0.0.0` to a package with no version.
    fn has_version(&self) -> bool {
        self.version != "0.0.0"
    }
}

/// The Git repository of the project.
#[derive(Debug)]
struct Repo<'a> {
    root: &'a Path,
    remote: String,
    /// The URLs of the remote, to fetch and to push. They can have a
    /// password, so no message shows them.
    urls: Vec<String>,
    /// The commit that gets the tag.
    commit: String,
    /// The directory of the project in the repository, or an empty string.
    prefix: String,
}

/// What the remote has.
#[derive(Debug, Default)]
struct Refs {
    /// The commits of the branches.
    heads: Vec<String>,
    /// The commit of the tag of the version.
    tag: Option<String>,
}

impl Refs {
    /// Read the output of `git ls-remote --heads --tags`.
    fn parse(list: &str, tag: &str) -> Self {
        let mut refs = Self::default();
        let name = format!("refs/tags/{tag}");
        let peeled = format!("{name}^{{}}");
        let mut own = None;
        for (commit, at) in list.lines().filter_map(|line| line.split_once('\t')) {
            if at.starts_with("refs/heads/") {
                refs.heads.push(commit.to_owned());
            } else if at == name {
                own = Some(commit.to_owned());
            } else if at == peeled {
                // The commit of an annotated tag.
                refs.tag = Some(commit.to_owned());
            }
        }
        refs.tag = refs.tag.or(own);
        refs
    }
}

impl<'a> Repo<'a> {
    fn open(root: &'a Path, remote: Option<&str>) -> Result<Self, Diagnostic> {
        let line = |args: &[&str]| -> Result<Option<String>, Diagnostic> {
            let done = git(root, args)?;
            Ok(done.status.success().then(|| text(&done.stdout)))
        };
        let Some(prefix) = line(&["rev-parse", "--show-prefix"])? else {
            return Err(Diagnostic::new(
                Code::GitNotFound,
                format!("`{}` is not in a Git repository", root.display()),
            )
            .hint("A version is a Git tag. Run `git init`, commit the project and push it"));
        };
        let head = ["rev-parse", "--verify", "--quiet", "HEAD^{commit}"];
        let Some(commit) = line(&head)? else {
            return Err(
                Diagnostic::new(Code::GitNotFound, "the repository has no commit")
                    .hint("Commit the project and push it"),
            );
        };
        let remote = match remote {
            Some(remote) => remote.to_owned(),
            None => match line(&["symbolic-ref", "--quiet", "--short", "HEAD"])? {
                Some(branch) => line(&["config", &format!("branch.{branch}.remote")])?,
                None => None,
            }
            .filter(|remote| remote != ".")
            .unwrap_or_else(|| "origin".to_owned()),
        };
        let fetch = line(&["remote", "get-url", "--", &remote])?;
        let push = line(&["remote", "get-url", "--push", "--", &remote])?;
        let urls: Vec<String> = fetch.into_iter().chain(push).collect();
        if urls.is_empty() {
            return Err(Diagnostic::new(
                Code::GitNotFound,
                format!("the repository has no remote `{remote}`"),
            )
            .hint("Add the server with `git remote add origin URL`, or name one with `--remote`"));
        }
        Ok(Self {
            root,
            remote,
            urls,
            commit,
            prefix,
        })
    }

    fn git(&self, args: &[&str]) -> Result<Done, Diagnostic> {
        git(self.root, args)
    }

    /// Run git and give what it wrote to stdout, or an empty string if it
    /// fails.
    fn read(&self, args: &[&str]) -> Result<String, Diagnostic> {
        let done = self.git(args)?;
        Ok(if done.status.success() {
            text(&done.stdout)
        } else {
            String::new()
        })
    }

    /// What git wrote to stderr, with no password of a URL.
    fn message(&self, done: &Done) -> String {
        self.urls.iter().fold(text(&done.stderr), |text, url| {
            text.replace(url, &zan_http::redact_url(url))
        })
    }

    /// Ask the remote.
    fn refs(&self, tag: &str) -> Result<Refs, Diagnostic> {
        let done = self.git(&["ls-remote", "--heads", "--tags", "--", &self.remote])?;
        if !done.status.success() {
            return Err(Diagnostic::new(
                Code::RequestFailed,
                format!("git cannot read the remote `{}`", self.remote),
            )
            .cause(self.message(&done)));
        }
        Ok(Refs::parse(&text(&done.stdout), tag))
    }

    /// The files that differ from the commit, and new files that Git does
    /// not ignore.
    fn changed(&self) -> Result<Vec<String>, Diagnostic> {
        let done = self.git(&["status", "--porcelain", "--untracked-files=normal"])?;
        if !done.status.success() {
            return Err(Diagnostic::new(Code::GitNotFound, "`git status` failed")
                .cause(self.message(&done)));
        }
        // Each line has two letters and a space before the name.
        let list = String::from_utf8_lossy(&done.stdout);
        Ok(list
            .lines()
            .filter_map(|line| line.get(3..))
            .map(str::to_owned)
            .collect())
    }

    /// Git has a file at `path`, or a file below it.
    fn has(&self, path: &str) -> Result<bool, Diagnostic> {
        let done = self.git(&["ls-files", "--error-unmatch", "--", path])?;
        Ok(done.status.success())
    }

    /// A branch of the remote has the commit.
    fn is_pushed(&self, refs: &Refs) -> Result<bool, Diagnostic> {
        if refs.heads.contains(&self.commit) {
            return Ok(true);
        }
        let known = format!("refs/remotes/{}/", self.remote);
        let list = self.read(&["for-each-ref", "--contains", &self.commit, &known])?;
        Ok(!list.is_empty())
    }

    /// The commit of the tag in this clone.
    fn local_tag(&self, tag: &str) -> Result<Option<String>, Diagnostic> {
        let rev = format!("refs/tags/{tag}^{{commit}}");
        let commit = self.read(&["rev-parse", "--verify", "--quiet", &rev])?;
        Ok(Some(commit).filter(|commit| !commit.is_empty()))
    }

    /// The build and the tests changed nothing, and nobody made a commit
    /// in the meantime.
    fn unchanged(&self, package: &Package) -> Result<(), Diagnostic> {
        let mut problems = Vec::new();
        if self.read(&["rev-parse", "HEAD"])? != self.commit {
            problems.push("there is a new commit since zan started".to_owned());
        }
        let changed = self.changed()?;
        if !changed.is_empty() {
            problems.push(format!(
                "the build or the tests changed {}",
                names(&changed)
            ));
        }
        if problems.is_empty() {
            Ok(())
        } else {
            Err(not_ready(package, problems))
        }
    }

    /// The owner of the repository, if the remote is on GitHub.
    fn owner(&self) -> Option<String> {
        self.urls.iter().find_map(|url| github_owner(url))
    }
}

/// The owner in a URL of GitHub: `https://github.com/OWNER/REPO`,
/// `git@github.com:OWNER/REPO` or `ssh://git@github.com/OWNER/REPO`.
fn github_owner(url: &str) -> Option<String> {
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    // The part before `@` can have a `:` between the user and a password.
    let server_end = rest.find('/').unwrap_or(rest.len());
    let user_end = rest[..server_end].rfind('@').map_or(0, |at| at + 1);
    let (host, repo) = rest[user_end..].split_once(['/', ':'])?;
    let owner = repo.split('/').next()?;
    (host.eq_ignore_ascii_case("github.com") && !owner.is_empty()).then(|| owner.to_owned())
}

/// All that must change before the version can go out.
fn problems(
    package: &Package,
    repo: &Repo<'_>,
    refs: &Refs,
    global: &GlobalArgs,
    out: &Output,
) -> Result<Vec<String>, Diagnostic> {
    let mut problems = Vec::new();
    let tag = package.tag();
    let lakefile = if repo.root.join("lakefile.lean").is_file() {
        "lakefile.lean"
    } else {
        "lakefile.toml"
    };
    if !package.has_version() {
        let line = if lakefile == "lakefile.lean" {
            "version := v!\"0.1.0\""
        } else {
            "version = \"0.1.0\""
        };
        problems.push(format!(
            "{lakefile} has no version. Add one, for example `{line}`"
        ));
    } else if refs.tag.is_some() {
        problems.push(format!(
            "`{}` has the tag `{tag}` on another commit. Raise the version in {lakefile}",
            repo.remote
        ));
    } else if repo.local_tag(&tag)?.is_some_and(|c| c != repo.commit) {
        problems.push(format!(
            "this clone has the tag `{tag}` on another commit. Raise the version in {lakefile}, or remove the tag with `git tag -d {tag}`"
        ));
    }
    let changed = repo.changed()?;
    if !changed.is_empty() {
        problems.push(format!("not committed: {}", names(&changed)));
    }
    if !repo.is_pushed(refs)? {
        problems.push(format!(
            "`{}` does not have the current commit. Run `git push`",
            repo.remote
        ));
    }
    manifest_problems(repo, &mut problems, global, out)?;
    Ok(problems)
}

/// The problems of `lake-manifest.json`.
fn manifest_problems(
    repo: &Repo<'_>,
    problems: &mut Vec<String>,
    global: &GlobalArgs,
    out: &Output,
) -> Result<(), Diagnostic> {
    let file = DEFAULT_MANIFEST_FILE;
    let Some((_, manifest)) = crate::lock::read_manifest(repo.root, file)? else {
        problems.push(format!(
            "there is no {file}. Run `zan lock` and commit the file"
        ));
        return Ok(());
    };
    if !repo.has(file)? {
        problems.push(format!("Git does not have {file}. Commit the file"));
    }
    for entry in &manifest.packages {
        if let Source::Path { dir, .. } = &entry.source
            && !repo.has(dir)?
        {
            problems.push(format!(
                "the package `{}` is in `{dir}`, which is not in the repository. Use its Git repository",
                entry.name.to_string_unescaped()
            ));
        }
    }
    let (_, differences) = crate::lock::differences(global, out)?;
    if !differences.is_empty() {
        for difference in &differences {
            out.warn_diagnostic(difference);
        }
        problems.push(format!(
            "{file} does not match the lakefile. Run `zan lock` and commit the file"
        ));
    }
    Ok(())
}

fn not_ready(package: &Package, problems: Vec<String>) -> Diagnostic {
    let version = if package.has_version() {
        format!(" {}", package.version)
    } else {
        String::new()
    };
    let message = format!("`{}`{version} is not ready to be published", package.name);
    problems
        .into_iter()
        .fold(Diagnostic::new(Code::NotReady, message), Diagnostic::detail)
}

/// The names of the first files, and how many more there are.
fn names(files: &[String]) -> String {
    let shown: Vec<String> = files.iter().take(SHOWN).map(|f| format!("`{f}`")).collect();
    let shown = shown.join(", ");
    match files.len().saturating_sub(SHOWN) {
        0 => shown,
        more => format!(
            "{shown} and {}",
            format::count(more as u64, "more file", "more files")
        ),
    }
}

/// Say what stops Reservoir. The tag is still good for each project that
/// names the repository.
fn advise(package: &Package, repo: &Repo<'_>, out: &Output) {
    if !package.index {
        out.note("the lakefile says `reservoir = false`, so Reservoir will not list this package");
        return;
    }
    if repo.owner().is_none() {
        out.note(&format!(
            "`{}` is not on GitHub, and Reservoir lists only packages on GitHub",
            repo.remote
        ));
        return;
    }
    if !repo.prefix.is_empty() {
        out.warn(
            "Reservoir will not list this package, because it is not in the top directory of its repository",
        );
    }
    if !package.license {
        out.warn(
            "the package has no `LICENSE` file, and Reservoir lists only packages with an open source license",
        );
    }
}

/// Build the default targets, and run the tests if the project has some.
fn verify(global: &GlobalArgs, out: &Output) -> Result<ExitCode, Diagnostic> {
    let build = BuildArgs {
        targets: Vec::new(),
        allow_build: None,
        keep_going: false,
        fail_fast: false,
        timings: false,
        engine: EngineArgs {
            engine: None,
            verify_with_lake: false,
        },
    };
    let code = build::build(&build, &gate::Command::Zan(&[]), None, global, out)?;
    if code != ExitCode::SUCCESS {
        return Ok(code);
    }
    if !drivers::has_tests(global)? {
        out.note("the project has no test driver, so zan ran no tests");
        return Ok(code);
    }
    let test = TestArgs {
        drivers: Vec::new(),
        allow_build: None,
        args: Vec::new(),
    };
    Ok(drivers::run_test(&test, global, out))
}

fn confirm(package: &Package, repo: &Repo<'_>) -> bool {
    let mut err = io::stderr().lock();
    let _ = write!(
        err,
        "Push the tag {} ({}) to {}? [y/N] ",
        package.tag(),
        &repo.commit[..repo.commit.len().min(10)],
        repo.remote
    );
    let _ = err.flush();
    let mut answer = String::new();
    if io::stdin().lock().read_line(&mut answer).is_err() {
        return false;
    }
    matches!(answer.trim(), "y" | "Y" | "yes" | "Yes" | "YES")
}

/// Make the tag and push it. If the push fails, a tag that zan made goes
/// away again.
fn push(package: &Package, repo: &Repo<'_>, global: &GlobalArgs) -> Result<(), Diagnostic> {
    let tag = package.tag();
    let made = repo.local_tag(&tag)?.is_none();
    if made {
        make_tag(package, repo)?;
    }
    let undo = |diagnostic: Diagnostic| {
        if made {
            let _ = repo.git(&["tag", "--delete", &tag]);
        }
        diagnostic
    };
    // A lakefile can say which tags are versions.
    let done = lake(repo.root, &["version-tags"], global).map_err(undo)?;
    if done.status.success() && !text(&done.stdout).lines().any(|line| line == tag) {
        let problem = format!(
            "`versionTags` in the lakefile does not match the tag `{tag}`, so Reservoir would not see the version"
        );
        return Err(undo(not_ready(package, vec![problem])));
    }
    let done = repo
        .git(&["push", "--", &repo.remote, &format!("refs/tags/{tag}")])
        .map_err(undo)?;
    if done.status.success() {
        return Ok(());
    }
    Err(undo(
        Diagnostic::new(
            Code::RequestFailed,
            format!("git cannot push the tag `{tag}` to `{}`", repo.remote),
        )
        .cause(repo.message(&done)),
    ))
}

/// Make an annotated tag, which has a date and an author. Git signs it if
/// the user has set that, and then it can ask for a password.
fn make_tag(package: &Package, repo: &Repo<'_>) -> Result<(), Diagnostic> {
    let (tag, message) = (
        package.tag(),
        format!("{} {}", package.name, package.version),
    );
    let status = Command::new("git")
        .args([
            "tag",
            "--annotate",
            "--message",
            &message,
            &tag,
            &repo.commit,
        ])
        .current_dir(repo.root)
        .stdout(Stdio::null())
        .status()
        .map_err(|e| git_error(&e))?;
    if status.success() {
        return Ok(());
    }
    Err(Diagnostic::new(
        Code::GitNotFound,
        format!("git cannot make the tag `{tag}`"),
    ))
}

/// When Reservoir shows the version.
fn reservoir(package: &Package, owner: &str, cx: &Context, global: &GlobalArgs) -> String {
    let listed = crate::net::client(global).ok().and_then(|client| {
        let store = Store::open(&cx.dirs.cache).ok()?;
        let api = zan_reservoir::api_url(|name| std::env::var(name).ok());
        zan_reservoir::Reservoir::new(&client, api, &store)
            .refresh(true)
            .package(owner, &package.name)
            .ok()
    });
    match listed {
        Some(Some(_)) => format!(
            "Reservoir looks for new versions about once a day: https://reservoir.lean-lang.org/@{owner}/{}",
            package.name
        ),
        Some(None) => "Reservoir does not list this package yet. It adds a public repository on GitHub by itself, when the repository has an open source license and 2 stars".to_owned(),
        None => "Reservoir looks for new versions about once a day".to_owned(),
    }
}

/// Run the Lake of the project and keep what it writes.
fn lake(root: &Path, words: &[&str], global: &GlobalArgs) -> Result<Done, Diagnostic> {
    let toolchain = global.toolchain.as_deref();
    proxy::lake_output_in(root, toolchain, words, build::frozen_vars(global), global)
}

fn git(root: &Path, args: &[&str]) -> Result<Done, Diagnostic> {
    Command::new("git")
        .args(args)
        .current_dir(root)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| git_error(&e))
}

fn git_error(e: &io::Error) -> Diagnostic {
    let code = if e.kind() == io::ErrorKind::NotFound {
        Code::GitMissing
    } else {
        Code::RequestFailed
    };
    Diagnostic::new(code, "zan could not run git").cause(e.to_string())
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).trim().to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_package_as_lake_writes_it() {
        let json = br#"{"name": "\u00abmy-tool\u00bb", "version": "1.2.0", "versionTags": [],
            "license": "", "licenseFiles": ["LICENSE"], "doIndex": true}"#;
        let package = Package::parse(json).unwrap();
        assert_eq!(package.name, "my-tool");
        assert_eq!(package.tag(), "v1.2.0");
        assert!(package.has_version() && package.license && package.index);
        let json = br#"{"name": "a", "version": "0.0.0", "licenseFiles": [], "doIndex": false}"#;
        let package = Package::parse(json).unwrap();
        assert!(!package.has_version() && !package.license && !package.index);
        assert!(Package::parse(b"{}").is_none());
    }

    #[test]
    fn the_refs_of_a_remote() {
        let list = "aa\trefs/heads/main\nbb\trefs/tags/v1.0.0\ncc\trefs/tags/v1.0.0^{}\ndd\trefs/tags/v1.0.1\n";
        let refs = Refs::parse(list, "v1.0.0");
        assert_eq!(refs.heads, ["aa"]);
        assert_eq!(refs.tag.as_deref(), Some("cc"));
        assert_eq!(Refs::parse(list, "v1.0.1").tag.as_deref(), Some("dd"));
        assert_eq!(Refs::parse(list, "v1.0").tag, None);
    }

    #[test]
    fn the_owner_on_github() {
        for url in [
            "https://github.com/acme/demo.git",
            "https://user:secret@github.com/acme/demo",
            "git@github.com:acme/demo.git",
            "ssh://git@github.com/acme/demo",
        ] {
            assert_eq!(github_owner(url).as_deref(), Some("acme"), "{url}");
        }
        for url in ["https://example.com/acme/demo", "/srv/git/demo", "../demo"] {
            assert_eq!(github_owner(url), None, "{url}");
        }
    }

    #[test]
    fn a_long_list_of_files_is_short() {
        let files: Vec<String> = (1..=7).map(|n| format!("{n}.lean")).collect();
        assert_eq!(names(&files[..2]), "`1.lean`, `2.lean`");
        assert!(names(&files).ends_with("`5.lean` and 2 more files"));
    }
}
