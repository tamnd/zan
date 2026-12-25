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
//! files (see [`prune`]). Later Mathlib versions do not do this, and then
//! zan does nothing.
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
    prune(root, &package, out)?;
    save_mark(root, &package);
    Ok(())
}

/// Remove the `lib` and `ir` directories of the release, as Mathlib does:
/// the Mathlib cache has these files, and the unpack after this puts them
/// back.
///
/// First zan removes the record of the last get. So if the unpack fails or
/// stops after this, the next get does not trust that record: it reads
/// each trace and unpacks the modules of ProofWidgets again.
///
/// In a project that links a shared build tree, the directories are those
/// of the project, and the files in them are hard links to the tree. The
/// removal removes the links and does not change the tree, and the get
/// links the files again. The removal does not follow a symbolic link. If
/// `.lake` or `.lake/build` of the package is one, zan removes nothing and
/// warns: the unpack then checks each module against its trace.
fn prune(root: &Path, package: &Package, out: &Output) -> Result<(), Diagnostic> {
    let build = package.build_dir();
    let own = fs::canonicalize(&package.dir).map(|dir| dir.join(".lake/build"));
    if fs::canonicalize(&build).ok() != own.ok() {
        out.warn(&format!(
            "zan did not remove the lib and ir directories of the cloud release of ProofWidgets: \
             {} is a link",
            build.display()
        ));
        return Ok(());
    }
    zan_cache_mathlib::forget(root).map_err(|e| e.to_diagnostic())?;
    for dir in ["lib", "ir"] {
        let dir = build.join(dir);
        match zan_fs::remove_dir_all(&dir) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                return Err(crate::gc_data::io_error("remove", &dir, e));
            }
            _ => {}
        }
    }
    Ok(())
}

/// The error when Lake could not do `what`, with the end of its output.
fn failed(what: &str, output: &Process) -> Diagnostic {
    let text = String::from_utf8_lossy(&output.stdout).into_owned()
        + &String::from_utf8_lossy(&output.stderr);
    let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    // zan shows this error only at the end of a get that did all its other
    // steps (see `cache_get::finish`), so the first detail is true.
    let mut diagnostic = Diagnostic::new(
        Code::ArtifactMissing,
        format!("Lake could not {what} ({})", output.status),
    )
    .detail("zan did all the other steps of the get");
    for line in &lines[lines.len().saturating_sub(20)..] {
        diagnostic = diagnostic.detail(*line);
    }
    diagnostic.hint(format!(
        "Run `lake build {RELEASE}` to see the full output of Lake, then run the get again"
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
    fn prune_removes_the_record_of_the_get_then_lib_and_ir() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let pw = package(root);
        let record = root.join(".lake/zan/mathlib-cache-v1");
        write(&record, "record");
        write(&pw.dir.join(".lake/build/lib/lean/ProofWidgets.olean"), "o");
        write(&pw.dir.join(".lake/build/ir/ProofWidgets.c"), "c");
        write(&pw.dir.join(".lake/build/js/a.js"), "js");
        prune(root, &pw, &Output::new(&GlobalArgs::default())).unwrap();
        assert!(!record.exists(), "the next get must not trust the record");
        assert!(!pw.dir.join(".lake/build/lib").exists());
        assert!(!pw.dir.join(".lake/build/ir").exists());
        assert!(pw.dir.join(".lake/build/js/a.js").exists());
        // Nothing to remove is no error.
        prune(root, &pw, &Output::new(&GlobalArgs::default())).unwrap();
    }

    /// A project that links a shared build tree has hard links to the
    /// read-only files of the tree. The removal removes the links only.
    #[test]
    fn prune_does_not_change_a_shared_tree() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("project");
        let pw = package(&root);
        let shared = tmp.path().join("store/tree/ProofWidgets.olean");
        write(&shared, "tree");
        let mut perms = fs::metadata(&shared).unwrap().permissions();
        perms.set_readonly(true);
        fs::set_permissions(&shared, perms).unwrap();
        let linked = pw.dir.join(".lake/build/lib/lean/ProofWidgets.olean");
        fs::create_dir_all(linked.parent().unwrap()).unwrap();
        fs::hard_link(&shared, &linked).unwrap();
        prune(&root, &pw, &Output::new(&GlobalArgs::default())).unwrap();
        assert!(!linked.exists());
        assert_eq!(fs::read_to_string(&shared).unwrap(), "tree");
        assert!(fs::metadata(&shared).unwrap().permissions().readonly());
    }

    /// When `.lake/build` of the package is a symbolic link, zan removes
    /// nothing, also not the record of the get.
    #[cfg(unix)]
    #[test]
    fn prune_does_not_go_through_a_linked_build_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("project");
        let pw = package(&root);
        let other = tmp.path().join("store/build");
        write(&other.join("lib/lean/ProofWidgets.olean"), "o");
        write(&other.join("ir/ProofWidgets.c"), "c");
        fs::create_dir_all(pw.dir.join(".lake")).unwrap();
        std::os::unix::fs::symlink(&other, pw.build_dir()).unwrap();
        let record = root.join(".lake/zan/mathlib-cache-v1");
        write(&record, "record");
        prune(&root, &pw, &Output::new(&GlobalArgs::default())).unwrap();
        assert!(other.join("lib/lean/ProofWidgets.olean").exists());
        assert!(other.join("ir/ProofWidgets.c").exists());
        assert!(record.exists());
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
