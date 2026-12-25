//! The cloud release of ProofWidgets, which the `get` of Mathlib
//! v4.25.0-rc2 to v4.29.x fetches (`getProofWidgets` in its
//! `Cache/Requests.lean`).
//!
//! The release has the `.js` files of ProofWidgets. The Mathlib cache does
//! not have them, so without the release Lake wants to build them with
//! npm. zan does what Mathlib does, in the same order: before the unpack,
//! it asks Lake if the release is up to date (`lake build --no-build
//! proofwidgets:release`, which exits with 3 if not), lets Lake fetch it
//! (`lake build proofwidgets:release`), and then removes the `lib` and
//! `ir` directories of the release, because the Mathlib cache has these
//! files. Later Mathlib versions do not do this, and then zan does
//! nothing.
//!
//! Lake keeps the trace of the release next to its archive, in
//! `.lake/<archive>.trace` of the package. After Lake got the release or
//! said that it is up to date, zan writes [`MARK`] with the commit of
//! ProofWidgets and the text of that trace. When the mark, the trace and
//! the `.js` files agree, the release is in place and zan does not start
//! Lake.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Output as Process;

use zan_cache_mathlib::Project;
use zan_cli::args::GlobalArgs;
use zan_errors::{Code, Diagnostic};

use crate::Output;

/// The Lake target of the release.
const RELEASE: &str = "proofwidgets:release";

/// The name of the package in the manifest.
const PACKAGE: &str = "proofwidgets";

/// The record of zan for the release, relative to the project.
pub(crate) const MARK: &str = ".lake/zan/proofwidgets-release.json";

/// The ProofWidgets package of a project.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Package {
    /// The directory of the package.
    dir: PathBuf,
    /// The commit of the manifest.
    rev: String,
}

impl Package {
    fn build_dir(&self) -> PathBuf {
        self.dir.join(".lake/build")
    }

    /// Whether the build directory has a `.js` file of the release.
    fn has_js(&self) -> bool {
        fs::read_dir(self.build_dir().join("js")).is_ok_and(|mut d| d.next().is_some())
    }

    /// The name and the text of the trace of the release in `.lake` of the
    /// package, if there is exactly one.
    fn trace(&self) -> Option<(String, String)> {
        let mut found = fs::read_dir(self.dir.join(".lake"))
            .ok()?
            .filter_map(Result::ok)
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|name| name.ends_with(".tar.gz.trace"));
        let name = found.next()?;
        if found.next().is_some() {
            return None;
        }
        let text = fs::read_to_string(self.dir.join(".lake").join(&name)).ok()?;
        Some((name, text))
    }
}

/// The ProofWidgets package of `project`, if its Mathlib fetches the
/// release.
fn package(project: &Project) -> Option<Package> {
    let mathlib = project.root().join(project.mathlib_dir());
    if !zan_cache_mathlib::location::requests_has(&mathlib, RELEASE) {
        return None;
    }
    let manifest = project.manifest();
    let index = manifest
        .packages
        .iter()
        .position(|p| p.name.to_string_unescaped().eq_ignore_ascii_case(PACKAGE))?;
    let rev = match &manifest.packages[index].source {
        zan_manifest::Source::Git { rev, .. } => rev.clone(),
        zan_manifest::Source::Path { .. } => return None,
    };
    let dir = project.root().join(project.search_path().get(index)?);
    Some(Package { dir, rev })
}

/// The text of [`MARK`] for `package` with this trace.
fn mark_text(package: &Package, trace: &(String, String)) -> String {
    serde_json::json!({
        "rev": package.rev,
        "trace": trace.0,
        "text": trace.1,
    })
    .to_string()
}

/// Whether the release of `package` is in place in the project at `root`:
/// [`MARK`] names the commit and the trace that are there, and the build
/// directory has the `.js` files.
fn in_place(root: &Path, package: &Package) -> bool {
    let Ok(mark) = fs::read_to_string(root.join(MARK)) else {
        return false;
    };
    package.has_js()
        && package
            .trace()
            .is_some_and(|trace| mark.trim_end() == mark_text(package, &trace))
}

fn save_mark(root: &Path, package: &Package) {
    let path = root.join(MARK);
    let Some(trace) = package.trace() else {
        let _ = zan_fs::remove_file(&path);
        return;
    };
    if let Some(dir) = path.parent() {
        let _ = fs::create_dir_all(dir);
    }
    let _ = zan_fs::write_atomic(&path, (mark_text(package, &trace) + "\n").as_bytes());
}

/// Whether a get of `project` must do nothing for the release: its Mathlib
/// does not fetch it, or it is in place. This starts no process.
pub(crate) fn ready(project: &Project) -> bool {
    package(project).is_none_or(|package| in_place(project.root(), &package))
}

/// Get the release for `project`, as the `get` of Mathlib does, before the
/// unpack. `toolchain` waits for the toolchain and gives the toolchain to
/// run Lake with. Offline, zan does not start Lake, and it warns if the
/// `.js` files are not there.
pub(crate) fn get(
    project: &Project,
    toolchain: impl FnOnce() -> Result<Option<String>, Diagnostic>,
    global: &GlobalArgs,
    out: &Output,
) -> Result<(), Diagnostic> {
    let Some(package) = package(project) else {
        return Ok(());
    };
    let root = project.root();
    if in_place(root, &package) {
        return Ok(());
    }
    if global.offline {
        if !package.has_js() {
            out.warn(&format!(
                "zan is offline, so it did not get the cloud release of ProofWidgets, \
                 and {} has no .js files. Lake will want to build them with npm. \
                 Run the same command once without --offline",
                package.build_dir().join("js").display()
            ));
        }
        return Ok(());
    }
    let toolchain = toolchain()?;
    let lake =
        |args: &[&str]| crate::proxy::lake_output_in(root, toolchain.as_deref(), args, &[], global);
    if package.build_dir().exists() {
        let check = lake(&["build", "--no-build", RELEASE])?;
        match check.status.code() {
            Some(0) => {
                save_mark(root, &package);
                return Ok(());
            }
            Some(3) => {}
            _ => return Err(failed("check the cloud release of ProofWidgets", &check)),
        }
    }
    out.summary("Getting the cloud release of ProofWidgets");
    let fetch = lake(&["build", RELEASE])?;
    if !fetch.status.success() {
        return Err(failed("get the cloud release of ProofWidgets", &fetch));
    }
    // The Mathlib cache has these files. zan unpacks them after this.
    for dir in ["lib", "ir"] {
        let dir = package.build_dir().join(dir);
        match zan_fs::remove_dir_all(&dir) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                return Err(crate::gc_data::io_error("remove", &dir, e));
            }
            _ => {}
        }
    }
    save_mark(root, &package);
    Ok(())
}

/// The error when Lake could not do `what`, with the end of its output.
fn failed(what: &str, output: &Process) -> Diagnostic {
    let text = String::from_utf8_lossy(&output.stdout).into_owned()
        + &String::from_utf8_lossy(&output.stderr);
    let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    let mut diagnostic = Diagnostic::new(
        Code::ArtifactMissing,
        format!("Lake could not {what} ({})", output.status),
    );
    for line in &lines[lines.len().saturating_sub(20)..] {
        diagnostic = diagnostic.detail(*line);
    }
    diagnostic.hint(format!(
        "zan kept the modules that it unpacked. Run `lake build {RELEASE}` to see the full output of Lake, then run the get again"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn package(dir: &Path) -> Package {
        Package {
            dir: dir.join(".lake/packages/proofwidgets"),
            rev: "abc".to_owned(),
        }
    }

    fn write(path: &Path, text: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    #[test]
    fn the_mark_the_trace_and_the_js_say_that_the_release_is_in_place() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let pw = package(root);
        assert!(!in_place(root, &pw));
        let trace = pw.dir.join(".lake/ProofWidgets4-linux.tar.gz.trace");
        write(&trace, "123\n");
        write(&pw.dir.join(".lake/build/js/a.js"), "");
        assert!(!in_place(root, &pw), "no mark");
        save_mark(root, &pw);
        assert!(in_place(root, &pw));
        // Another commit after `lake update`.
        let moved = Package {
            rev: "def".to_owned(),
            ..pw.clone()
        };
        assert!(!in_place(root, &moved));
        // Another release.
        write(&trace, "456\n");
        assert!(!in_place(root, &pw));
        save_mark(root, &pw);
        assert!(in_place(root, &pw));
        // No .js files.
        fs::remove_file(pw.dir.join(".lake/build/js/a.js")).unwrap();
        assert!(!in_place(root, &pw));
    }

    #[test]
    fn no_trace_removes_the_mark() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let pw = package(root);
        write(&root.join(MARK), "old\n");
        save_mark(root, &pw);
        assert!(!root.join(MARK).exists());
    }
}
