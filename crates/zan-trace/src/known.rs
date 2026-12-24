//! The custom targets whose jobs zan computes: `widgetJsAll` of
//! ProofWidgets.
//!
//! The libraries of ProofWidgets need the target `widgetJsAll`, so the
//! trace of its job enters the `extraDep` input of each of their modules.
//! zan computes the job only for a lakefile that it knows: the SHA-256 of
//! `lakefile.lean`, with CRLF read as LF, must be in a table of tested
//! versions. Lean reads CRLF as LF, so the two files give the same
//! configuration. Any other edit gives another digest, and the modules
//! are unknown again.
//!
//! # The job of `widgetJsAll`
//!
//! The sources are the ProofWidgets lakefile (`widgetJsAllTarget`,
//! `widgetPackageLock` and the input targets), `InputDir.recFetch` in
//! `Build/InputFile.lean`, and `inputDir`, `inputTextFile`,
//! `buildFileAfterDep`, `buildArtifactUnlessUpToDate`, `fetchFileHash`
//! and `buildUnlessUpToDate` in `Build/Common.lean`. They are the same in
//! each tag that zan-trace tested, from v4.32.0 to v4.38.0-rc2.
//!
//! 1. `widgetJsSrcs`: each file under `widget/src` whose extension is
//!    `ts`, `tsx`, `js` or `jsx`, in the order of the full path. The trace
//!    mixes the text hash of each file (`Hash.ofText`: CRLF becomes LF).
//! 2. `widgetRollupConfig` and `widgetTsconfig`: the text hashes of
//!    `widget/rollup.config.js` and `widget/tsconfig.json`.
//! 3. `widgetPackageLock`: Lake runs `npm install` unless the `depHash` of
//!    `widget/package-lock.json.trace` is the text hash of
//!    `widget/package.json` mixed with the empty trace, and
//!    `package-lock.json` is there. The hash is then the one in
//!    `package-lock.json.hash`, if Lake can read it, or else the text hash
//!    of `package-lock.json`.
//! 4. The job trace mixes the four hashes. Lake registers the target, so
//!    the job is one leaf with the caption `<nil>` in the `extraDep` input
//!    of the library.
//! 5. Lake runs `npm clean-install` and `npm run build` unless the
//!    `depHash` of `widget/js/lake.trace` is the job hash mixed with
//!    `isDev = false`. The npm build does not change the job trace, so a
//!    module whose trace is the same stays up to date.
//!
//! zan assumes `lake build` with no `--rehash` (Lake then does not read
//! the `.hash` file), no `--old` (Lake then compares modification times)
//! and no `-K errorOnBuild` (the npm build is then an error). No other
//! `-K` option enters the job.
//!
//! The job is unknown if Lake runs `npm install` (rule 3), if the package
//! writes to Lake's artifact cache (Lake can then take another
//! `package-lock.json` from the cache), if a file under `widget/src` is a
//! symbolic link (Lake follows a link to a directory), if a name or a text
//! is not UTF-8, if a file cannot be read, or if zan-trace did not test
//! the Lake version.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use sha2::Digest as _;
use zan_hash::{Hash, bool_hash};

use crate::epoch::Epoch;
use crate::file::{TraceFile, read_hash_file};
use crate::probe;

/// The ProofWidgets lakefiles whose `widgetJsAll` job zan computes: the
/// SHA-256 of the text with LF line ends, the ProofWidgets4 commits with
/// that lakefile, and whether a person read the lakefile and found no
/// facet declaration and no other way to declare one (see
/// [`is_checked_for_facets`]).
const WIDGET_LAKEFILES: &[(&str, &str, bool)] = &[
    (
        "6595d250dd00c32ded9338d93f203d845a84826e5e6b4ed1c2407688b1da7f6d",
        "1e89957, 197b8bd, 2f0f352, b73b242, a4e3128",
        true,
    ),
    (
        "0a319fffbf511dab4c3307dc105f8e8fdb4f6160020995cef5f442061cc0abca",
        "df72b02, 106ff4f, 4be2e3d, a8acbfd, 6e311e2",
        true,
    ),
];

/// The target of the ProofWidgets libraries.
pub const WIDGET_TARGET: &str = "widgetJsAll";

/// What the plan says for a ProofWidgets lakefile that is not in the
/// table.
pub const UNKNOWN_WIDGET_LAKEFILE: &str =
    "zan does not know this version of the ProofWidgets lakefile yet";

/// The Lake tags whose rules for the job zan follows: all epochs. The
/// `widget` job of the trace-diff workflow checks each tested tag.
const WIDGET_EPOCHS: &[Epoch] = &[
    Epoch::V4_32,
    Epoch::V4_33,
    Epoch::V4_36,
    Epoch::V4_37,
    Epoch::V4_38,
];

/// The SHA-256 of a lakefile, with CRLF read as LF, in lowercase
/// hexadecimal.
pub fn lakefile_digest(bytes: &[u8]) -> String {
    let digest: [u8; 32] = sha2::Sha256::digest(zan_hash::crlf_to_lf(bytes)).into();
    digest.iter().fold(String::with_capacity(64), |mut s, b| {
        s.push(char::from(HEX[usize::from(b >> 4)]));
        s.push(char::from(HEX[usize::from(b & 15)]));
        s
    })
}

const HEX: &[u8; 16] = b"0123456789abcdef";

/// Whether the digest is that of a ProofWidgets lakefile whose job zan
/// computes.
pub fn is_known_widget_lakefile(digest: &str) -> bool {
    WIDGET_LAKEFILES.iter().any(|(d, _, _)| *d == digest)
}

/// Whether the digest is that of a known lakefile that declares no facet
/// and has no command that can declare one. Such a lakefile hides nothing
/// that changes the modules when Lake's `translate-config` reads it in
/// place of the probe, apart from its custom targets.
pub fn is_checked_for_facets(digest: &str) -> bool {
    WIDGET_LAKEFILES
        .iter()
        .any(|(d, _, checked)| *d == digest && *checked)
}

/// A custom target whose job zan computes.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum KnownDep {
    /// `widgetJsAll` of a known ProofWidgets lakefile. The value is the
    /// package directory.
    WidgetJsAll(PathBuf),
}

/// The job of a known target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KnownJob {
    /// The hash of the job trace.
    pub hash: Hash,
    /// Whether Lake replays the job (`widget/js/lake.trace` matches), or
    /// runs npm.
    pub up_to_date: bool,
}

impl KnownDep {
    /// The name of the target.
    pub fn target(&self) -> &'static str {
        match self {
            KnownDep::WidgetJsAll(_) => WIDGET_TARGET,
        }
    }

    /// Why Lake runs the job, for a module that builds.
    pub fn runs_note(&self) -> String {
        format!(
            "{} builds: widget/js/lake.trace does not match",
            self.target()
        )
    }

    /// What the plan says when Lake runs the job.
    pub fn not_planned(&self) -> String {
        format!(
            "{}: Lake runs npm (widget/js/lake.trace does not match)",
            self.target()
        )
    }

    /// Compute the job. The error says why zan does not know it.
    ///
    /// # Errors
    ///
    /// The cases of the module text: Lake runs `npm install`, the package
    /// writes to Lake's artifact cache, an untested Lake, a symbolic link,
    /// a name or a text that is not UTF-8, or a file that cannot be read.
    pub fn job(&self, epoch: Option<Epoch>, cache_write: bool) -> Result<KnownJob, String> {
        let KnownDep::WidgetJsAll(dir) = self;
        if !epoch.is_some_and(|e| WIDGET_EPOCHS.contains(&e)) {
            return Err(
                "zan follows its job only for the Lake tags that zan-trace tested".to_owned(),
            );
        }
        if cache_write {
            return Err(
                "the package writes to Lake's artifact cache, so Lake can take \
                        another package-lock.json from it"
                    .to_owned(),
            );
        }
        widget_job(&dir.join("widget"))
    }
}

/// The job of `widgetJsAll` with the files under `widget`.
fn widget_job(widget: &Path) -> Result<KnownJob, String> {
    let mut files = Vec::new();
    sources(&widget.join("src"), &mut files)?;
    files.sort();
    let src = files.iter().try_fold(Hash::NIL, |h, (_, path)| {
        Ok::<_, String>(h.mix(text_hash(path)?))
    })?;
    let rollup = text_hash(&widget.join("rollup.config.js"))?;
    let tsconfig = text_hash(&widget.join("tsconfig.json"))?;
    let lock = package_lock(widget)?;
    let hash = Hash::NIL.mix(src).mix(rollup).mix(tsconfig).mix(lock);
    let is_dev = Hash::of_hashable(bool_hash(false));
    let up_to_date = saved_dep_hash(&widget.join("js").join("lake.trace"))?
        .is_some_and(|saved| saved == hash.mix(is_dev));
    Ok(KnownJob { hash, up_to_date })
}

/// `widgetPackageLock`: the hash of `package-lock.json` if Lake does not
/// run `npm install`.
fn package_lock(widget: &Path) -> Result<Hash, String> {
    let file = widget.join("package-lock.json");
    let trace = widget.join("package-lock.json.trace");
    let dep_hash = Hash::NIL
        .mix(text_hash(&widget.join("package.json"))?)
        .mix(Hash::NIL);
    if saved_dep_hash(&trace)? != Some(dep_hash) || !probe::exists(&file) {
        return Err(format!(
            "{} does not match {}, so Lake runs `npm install`",
            trace.display(),
            widget.join("package.json").display()
        ));
    }
    let mut hash_file = file.as_os_str().to_owned();
    hash_file.push(".hash");
    // `Hash.load?` gives `none` on any error.
    if let Some(hash) = probe::read(Path::new(&hash_file))
        .ok()
        .and_then(|b| read_hash_file(&b))
    {
        return Ok(hash);
    }
    text_hash(&file)
}

/// The `depHash` of a trace file, or `None` if it is not there or Lake
/// cannot parse it: Lake then runs the build.
fn saved_dep_hash(path: &Path) -> Result<Option<Hash>, String> {
    match probe::read(path) {
        Ok(bytes) => Ok(TraceFile::parse(&bytes).ok().map(|f| f.dep_hash)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

/// `computeTextFileHash`: the file must be UTF-8.
fn text_hash(path: &Path) -> Result<Hash, String> {
    let bytes = probe::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    if std::str::from_utf8(&bytes).is_err() {
        return Err(format!("{} is not UTF-8", path.display()));
    }
    Ok(Hash::of_text(&bytes))
}

/// The files under `dir` that `widgetJsSrcs` takes, with the full path as
/// text, as Lake sorts them.
fn sources(dir: &Path, out: &mut Vec<(String, PathBuf)>) -> Result<(), String> {
    let err = |path: &Path, e: std::io::Error| format!("{}: {e}", path.display());
    for entry in probe::read_dir(dir).map_err(|e| err(dir, e))? {
        let entry = entry.map_err(|e| err(dir, e))?;
        let path = entry.path();
        let kind = probe::file_type(&entry).map_err(|e| err(&path, e))?;
        if kind.is_symlink() {
            return Err(format!("{} is a symbolic link", path.display()));
        }
        let Some(text) = path.to_str().map(str::to_owned) else {
            return Err(format!("the name {} is not UTF-8", path.display()));
        };
        if kind.is_dir() {
            sources(&path, out)?;
        } else if matches!(
            extension(&entry.file_name().to_string_lossy()),
            Some("ts" | "tsx" | "js" | "jsx")
        ) {
            out.push((text, path));
        }
    }
    Ok(())
}

/// `FilePath.extension`: the text after the last dot, with no extension
/// if the name starts with its only dot.
fn extension(name: &str) -> Option<&str> {
    match name.rfind('.') {
        None | Some(0) => None,
        Some(i) => Some(&name[i + 1..]),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    /// The hashes come from an independent script (Python), not from
    /// zan.
    const JOB: Hash = Hash(0x141f_310d_0743_806d);
    const LAKE_TRACE: Hash = Hash(0x3be3_a45a_3080_e1ea);
    const LOCK_DEP: Hash = Hash(0x402a_1a5d_7ea1_1a7f);

    fn write(root: &Path, rel: &str, bytes: &[u8]) {
        let path = root.join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap_or_else(|e| panic!("{e}"));
        }
        fs::write(path, bytes).unwrap_or_else(|e| panic!("{e}"));
    }

    fn trace(hash: Hash) -> Vec<u8> {
        TraceFile::new(hash, Vec::new(), None, serde_json::json!([]))
            .write()
            .into_bytes()
    }

    fn package() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let root = dir.path();
        for (rel, bytes) in [
            ("widget/src/index.ts", &b"export * from './sub/b'\n"[..]),
            ("widget/src/sub/b.tsx", b"export const b = 2\n"),
            ("widget/src/a.js", b"let a = 1\n"),
            ("widget/src/notes.md", b"not an input\n"),
            ("widget/rollup.config.js", b"export default {}\n"),
            ("widget/tsconfig.json", b"{}\n"),
            ("widget/package.json", b"{\"name\": \"w\"}\n"),
            ("widget/package-lock.json", b"{\"lockfileVersion\": 3}\n"),
        ] {
            write(root, rel, bytes);
        }
        write(root, "widget/package-lock.json.trace", &trace(LOCK_DEP));
        write(root, "widget/js/lake.trace", &trace(LAKE_TRACE));
        dir
    }

    fn job(root: &Path) -> Result<KnownJob, String> {
        KnownDep::WidgetJsAll(root.to_path_buf()).job(Some(Epoch::V4_36), false)
    }

    #[test]
    fn the_job_hash_is_the_one_of_lake() {
        let dir = package();
        let known = KnownJob {
            hash: JOB,
            up_to_date: true,
        };
        assert_eq!(job(dir.path()), Ok(known));
        for epoch in [Epoch::V4_32, Epoch::V4_33, Epoch::V4_37, Epoch::V4_38] {
            let dep = KnownDep::WidgetJsAll(dir.path().to_path_buf());
            assert_eq!(dep.job(Some(epoch), false), Ok(known));
        }
        // CRLF reads as LF.
        write(
            dir.path(),
            "widget/src/index.ts",
            b"export * from './sub/b'\r\n",
        );
        assert_eq!(job(dir.path()), Ok(known));
        // A file with another extension is not an input.
        write(dir.path(), "widget/src/sub/x.txt", b"x\n");
        assert_eq!(job(dir.path()), Ok(known));
        // Another `isDev` or no `lake.trace`: Lake runs npm.
        write(dir.path(), "widget/js/lake.trace", &trace(JOB));
        assert_eq!(job(dir.path()).map(|j| j.up_to_date), Ok(false));
        fs::remove_file(dir.path().join("widget/js/lake.trace")).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(job(dir.path()).map(|j| j.up_to_date), Ok(false));
    }

    #[test]
    fn a_changed_extra_or_missing_source_changes_the_hash() {
        let dir = package();
        write(dir.path(), "widget/src/a.js", b"let a = 3\n");
        let changed = KnownJob {
            hash: Hash(0x2a09_077b_8b3f_308c),
            up_to_date: false,
        };
        assert_eq!(job(dir.path()), Ok(changed));

        let dir = package();
        write(dir.path(), "widget/src/c.jsx", b"c\n");
        assert_eq!(
            job(dir.path()).map(|j| j.hash),
            Ok(Hash(0x7254_5777_03a0_9f6f))
        );

        let dir = package();
        fs::remove_file(dir.path().join("widget/src/index.ts")).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(
            job(dir.path()).map(|j| j.hash),
            Ok(Hash(0x8676_af35_4cb1_a5fa))
        );
    }

    #[test]
    fn the_hash_file_of_the_package_lock_comes_first() {
        let dir = package();
        write(
            dir.path(),
            "widget/package-lock.json.hash",
            b"00000000000000ff",
        );
        assert_eq!(
            job(dir.path()).map(|j| j.hash),
            Ok(Hash(0x287f_1ced_bf7d_4167))
        );
        // Lake cannot read 15 digits, so it hashes the text.
        write(
            dir.path(),
            "widget/package-lock.json.hash",
            b"0000000000000ff",
        );
        assert_eq!(job(dir.path()).map(|j| j.hash), Ok(JOB));
    }

    #[test]
    fn npm_install_and_other_cases_are_unknown() {
        let dir = package();
        let dep = KnownDep::WidgetJsAll(dir.path().to_path_buf());
        assert!(dep.job(None, false).is_err());
        assert!(dep.job(Some(Epoch::V4_36), true).is_err());

        write(dir.path(), "widget/package.json", b"{\"name\": \"v\"}\n");
        let why = job(dir.path()).err().unwrap_or_default();
        assert!(why.contains("npm install"), "{why}");

        let dir = package();
        fs::remove_file(dir.path().join("widget/package-lock.json"))
            .unwrap_or_else(|e| panic!("{e}"));
        assert!(job(dir.path()).is_err());

        let dir = package();
        write(dir.path(), "widget/src/bad.ts", b"\xff\n");
        assert!(job(dir.path()).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn a_symbolic_link_is_unknown() {
        let dir = package();
        std::os::unix::fs::symlink(
            dir.path().join("widget/src/sub"),
            dir.path().join("widget/src/link"),
        )
        .unwrap_or_else(|e| panic!("{e}"));
        let why = job(dir.path()).err().unwrap_or_default();
        assert!(why.contains("symbolic link"), "{why}");
    }

    #[test]
    fn the_extension_is_after_the_last_dot() {
        assert_eq!(extension("a.d.ts"), Some("ts"));
        assert_eq!(extension(".ts"), None);
        assert_eq!(extension("ts"), None);
        assert_eq!(extension("a."), Some(""));
    }

    #[test]
    fn the_digest_reads_crlf_as_lf() {
        let lf = b"import Lake\npackage p\n";
        let crlf = b"import Lake\r\npackage p\r\n";
        assert_eq!(lakefile_digest(lf), lakefile_digest(crlf));
        // `printf 'import Lake\npackage p\n' | shasum -a 256`
        assert_eq!(
            lakefile_digest(lf),
            "fd4c98a3eff5e3a1c2d57d026f103e8a688899a32ed5519cce8fbe22e7e2b875"
        );
        assert!(!is_known_widget_lakefile(&lakefile_digest(lf)));
    }
}
