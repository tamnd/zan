//! The registry of error and warning codes.
//!
//! Each code is `Z` and four digits. The first two digits are the family.
//! A code is never reused or renumbered. A retired code stays in this list.

use std::fmt;
use std::str::FromStr;

/// The level of a diagnostic.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Level {
    /// The operation did not complete.
    Error,
    /// The operation completed, but the user must know something.
    Warning,
}

impl Level {
    /// The label that zan prints before the code.
    pub const fn as_str(self) -> &'static str {
        match self {
            Level::Error => "error",
            Level::Warning => "warning",
        }
    }
}

impl fmt::Display for Level {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The family of a code. The family is the first two digits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Family {
    /// `Z01xx`: network, offline mode and transport.
    Network,
    /// `Z02xx`: builds.
    Build,
    /// `Z03xx`: projects and configuration.
    Project,
    /// `Z04xx`: resolution and upgrades.
    Resolution,
    /// `Z05xx`: toolchains and the store.
    Toolchain,
    /// `Z06xx`: editor, server and pool.
    Editor,
    /// `Z09xx`: internal errors.
    Internal,
}

/// Parse four ASCII digits at compile time.
const fn parse_digits(s: &str) -> u16 {
    let b = s.as_bytes();
    assert!(b.len() == 4, "a code has four digits");
    let mut n = 0u16;
    let mut i = 0;
    while i < 4 {
        assert!(b[i].is_ascii_digit(), "a code has only digits");
        n = n * 10 + (b[i] - b'0') as u16;
        i += 1;
    }
    n
}

macro_rules! codes {
    ($( $(#[$doc:meta])* $name:ident = ($num:literal, $level:ident, $summary:literal), )*) => {
        /// An error or warning code.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
        #[non_exhaustive]
        pub enum Code {
            $( $(#[$doc])* $name, )*
        }

        impl Code {
            /// All codes, in numeric order.
            pub const ALL: &'static [Code] = &[$( Code::$name, )*];

            /// The code as text, for example `Z0201`.
            pub const fn as_str(self) -> &'static str {
                match self {
                    $( Code::$name => concat!("Z", $num), )*
                }
            }

            /// The number of the code, for example `201` for `Z0201`.
            pub const fn number(self) -> u16 {
                match self {
                    $( Code::$name => parse_digits($num), )*
                }
            }

            /// The level that zan uses for this code.
            pub const fn level(self) -> Level {
                match self {
                    $( Code::$name => Level::$level, )*
                }
            }

            /// One sentence that tells what the code means.
            pub const fn summary(self) -> &'static str {
                match self {
                    $( Code::$name => $summary, )*
                }
            }
        }
    };
}

codes! {
    /// `--offline` is set, but the operation needs data that is not in the store.
    OfflineMissing = ("0101", Error, "The operation needs data that is not in the store, and offline mode is on"),
    /// A request failed after all retries.
    RequestFailed = ("0102", Error, "A request failed after all retries"),
    /// TLS certificate verification failed.
    TlsVerify = ("0103", Error, "TLS certificate verification failed"),
    /// The proxy is not configured correctly, or it needs authentication.
    ProxyConfig = ("0104", Error, "The HTTP proxy is not configured correctly or needs authentication"),
    /// The server rate limited zan after backoff.
    RateLimited = ("0105", Error, "The server rate limited the request"),
    /// Downloaded content failed verification. Nothing was stored.
    VerifyFailed = ("0106", Error, "Downloaded content failed verification"),
    /// Authentication is required, or the server rejected the credentials.
    AuthRequired = ("0107", Error, "Authentication is required or was rejected"),
    /// The host is not reachable.
    HostUnreachable = ("0108", Error, "The host is not reachable"),
    /// A Git remote or revision does not exist.
    GitNotFound = ("0109", Error, "The Git remote or revision does not exist"),

    /// zan refuses to compile modules of a dependency that has a remote cache.
    RefuseBuild = ("0201", Error, "zan refuses to compile modules that should come from the cache"),
    /// Lean reported errors in project modules.
    BuildFailed = ("0202", Error, "Lean reported errors and the build failed"),
    /// An import names a module that no package provides.
    UnknownModule = ("0203", Error, "An import names a module that no package provides"),
    /// The imports form a cycle.
    ImportCycle = ("0204", Error, "The imports form a cycle"),
    /// A `lean` process was killed.
    ProcessKilled = ("0205", Error, "A Lean process was killed"),
    /// An artifact that the build needs is not on disk.
    ArtifactMissing = ("0206", Error, "An artifact that the build needs is not on disk"),
    /// An `.olean` file was made by a different Lean.
    OleanMismatch = ("0207", Error, "An .olean file was made by a different Lean"),
    /// A trace that zan computed is different from the trace that Lake computed.
    TraceMismatch = ("0208", Error, "A trace from zan is different from the trace from Lake"),
    /// The named executable, test driver or target does not exist.
    UnknownTarget = ("0209", Error, "The target does not exist"),
    /// C compilation or linking failed.
    NativeFailed = ("0210", Error, "C compilation or linking failed"),
    /// `--allow-build` allowed a build of a dependency.
    BuildAllowed = ("0211", Warning, "A dependency will be built because --allow-build allows it"),
    /// `--no-delegate` is set, but the plan needs Lake.
    NoDelegate = ("0212", Error, "The plan needs Lake, and --no-delegate is set"),
    /// A rebuilt module has outputs that are different from the recorded trace.
    VerifyBuild = ("0213", Error, "A rebuilt module has different outputs from its recorded trace"),
    /// `zan watch` could not add a file watch and uses polling.
    WatchLimit = ("0214", Warning, "zan watch could not add a file watch and uses polling"),

    /// `zan init` found a lakefile and will not overwrite it.
    LakefileExists = ("0301", Error, "A lakefile exists and zan will not overwrite it"),
    /// zan cannot edit `lakefile.lean`.
    LakefileLean = ("0302", Error, "zan cannot edit lakefile.lean"),
    /// The package name is not known.
    UnknownPackage = ("0303", Error, "The package name is not known"),
    /// There is no project in this directory or in a parent directory.
    NoProject = ("0304", Error, "There is no project in this directory or in a parent directory"),
    /// `lakefile.toml` is not valid.
    LakefileInvalid = ("0305", Error, "lakefile.toml is not valid"),
    /// Evaluation of `lakefile.lean` failed.
    LakefileEval = ("0306", Error, "Evaluation of lakefile.lean failed"),
    /// `lake-manifest.json` cannot be read.
    ManifestUnreadable = ("0307", Error, "lake-manifest.json cannot be read"),
    /// The manifest does not match the lakefile, and `--locked` is set.
    ManifestOutOfDate = ("0308", Error, "The manifest does not match the lakefile, and --locked is set"),
    /// A zan setting is not valid.
    SettingInvalid = ("0309", Error, "A zan setting is not valid"),
    /// `lean-toolchain` cannot be parsed.
    ToolchainFileInvalid = ("0310", Error, "lean-toolchain cannot be parsed"),
    /// A package in `.lake/packages` was changed by hand.
    PackageModified = ("0311", Warning, "A package in .lake/packages was changed by hand"),
    /// `git` is not installed.
    GitMissing = ("0312", Error, "git is not installed"),
    /// Two module names differ only in case.
    CaseCollision = ("0313", Error, "Two module names differ only in case"),
    /// `lakefile.toml` has a key that zan does not know.
    UnknownKey = ("0314", Warning, "lakefile.toml has a key that zan does not know"),
    /// The name of a new package is not valid.
    PackageNameInvalid = ("0315", Error, "The package name is not valid"),
    /// `zan new` or `zan init` could not make a git repository.
    GitInitFailed = ("0316", Warning, "zan could not make a git repository"),
    /// zan cannot make an edit of the `[[require]]` entries of `lakefile.toml`.
    LakefileEdit = ("0317", Error, "zan cannot make this change to lakefile.toml"),
    /// `LAKE_SANDBOX=1` asks for a sandbox, and zan would run the code of a
    /// `lakefile.lean` outside one.
    LakefileSandbox = ("0318", Error, "LAKE_SANDBOX is set, and zan will not run lakefile code outside a sandbox"),
    /// A file of a package is not as in its pin, or a build file is not
    /// as in its trace.
    HashMismatch = ("0319", Error, "A file does not match its pin or its trace"),
    /// Lake changes the files of a package before it builds, so the files on
    /// the disk do not say what it builds.
    PackagesChange = ("0320", Error, "Lake changes the packages first, so zan cannot tell what it builds"),
    /// The build of a tool runs the code of a repository that the user did
    /// not allow yet.
    ToolNotAllowed = ("0321", Error, "The tool is not from a known repository, and you did not allow its build"),
    /// `zan publish` found something that must change first.
    NotReady = ("0322", Error, "The project is not ready to be published"),

    /// No set of versions satisfies the requirements.
    NoSolution = ("0401", Error, "No set of versions satisfies the requirements"),
    /// `zan upgrade` did not apply because the build failed.
    UpgradeFailed = ("0402", Error, "The upgrade did not apply because the build failed"),
    /// The dependencies need different toolchains.
    ToolchainConflict = ("0403", Error, "The dependencies need different toolchains"),
    /// The version, tag or revision does not exist.
    VersionNotFound = ("0404", Error, "The version, tag or revision does not exist"),
    /// Two packages have the same name but different sources.
    NameConflict = ("0405", Error, "Two packages have the same name but different sources"),
    /// Mathlib has no tag for the toolchain.
    NoMathlibTag = ("0406", Error, "Mathlib has no tag for the toolchain"),
    /// A newer version exists, but it needs a different toolchain.
    NewerNeedsToolchain = ("0407", Warning, "A newer version exists but needs a different toolchain"),
    /// A transitive pin conflict, or an update that has no effect.
    PinConflict = ("0408", Warning, "A parent package pins this package, so the update has no effect"),
    /// A new Mathlib project uses a toolchain that is not a release.
    MathlibNotRelease = ("0409", Warning, "The toolchain is not a release, so Mathlib may not work with it"),
    /// A package name or a path from a manifest, a lakefile or Reservoir
    /// leaves the directory that must hold it.
    UnsafePackagePath = ("0410", Error, "A package path leaves its directory"),
    /// The `PubGrub` solver cannot see what a dependency needs.
    RequirementsUnknown = ("0411", Warning, "zan did not check all the requirements of the dependencies"),

    /// The toolchain name is not known.
    UnknownToolchain = ("0501", Error, "The toolchain name is not known"),
    /// The toolchain has no build for this platform.
    NoPlatformBuild = ("0502", Error, "The toolchain has no build for this platform"),
    /// The toolchain archive checksum does not match the catalogue.
    ChecksumMismatch = ("0503", Error, "The toolchain archive checksum does not match the catalogue"),
    /// An archive contains an unsafe entry.
    UnsafeArchive = ("0504", Error, "An archive contains an unsafe entry"),
    /// A store object failed verification.
    ObjectCorrupt = ("0505", Warning, "A store object failed verification and was fetched again"),
    /// There is not enough free disk space.
    DiskFull = ("0506", Error, "There is not enough free disk space"),
    /// zan waited too long for a lock.
    LockTimeout = ("0507", Error, "zan waited too long for a lock"),
    /// Permission was denied in the store or the project.
    PermissionDenied = ("0508", Error, "Permission was denied"),
    /// A newer zan wrote the store, and this zan cannot read it.
    StoreTooNew = ("0509", Error, "A newer zan wrote the store"),
    /// zan could not reflink or hardlink, and uses copies.
    LinkFallback = ("0510", Warning, "zan could not reflink or hardlink, and uses copies"),
    /// Another toolchain manager comes before zan on `PATH`.
    PathShadowed = ("0511", Warning, "Another toolchain manager comes before zan on PATH"),
    /// An unmanaged toolchain is in use.
    UnmanagedToolchain = ("0512", Warning, "An unmanaged toolchain is in use"),
    /// Old files were in use, so zan could not remove them. A later run
    /// removes them.
    FilesInUse = ("0513", Warning, "Old files were in use during a tree swap"),
    /// A linked toolchain of elan points to a directory that is missing or
    /// has no `bin/lean`.
    LinkTargetMissing = ("0514", Error, "The target of a linked toolchain is missing"),
    /// An elan link points to a toolchain of zan, so zan does not remove it.
    ToolchainLinked = ("0515", Error, "An elan link points to the toolchain"),
    /// On Windows, another process has a file of the directory open, so zan
    /// cannot move the directory.
    DirInUse = ("0516", Error, "Another process uses a file in the directory"),
    /// zan cannot read its record of projects in `$ZAN_HOME`, so `zan gc`
    /// removes nothing.
    ProjectsUnreadable = ("0517", Error, "zan cannot read its record of projects"),
    /// zan does not work on a project with a Lean release this old. The
    /// proxies such as `lake` still run it.
    LeanTooOld = ("0518", Error, "The Lean release is too old for this command"),

    /// `setup-file`: imports need a build, and the editor asked for no builds.
    SetupNeedsBuild = ("0601", Error, "The imports need a build, and the editor asked for no builds"),
    /// `setup-file`: opening this file would compile a cached dependency.
    SetupRefuseBuild = ("0602", Error, "Opening this file would compile a cached dependency"),
    /// The language server did not start.
    ServerStart = ("0603", Error, "The language server did not start"),
    /// A pool worker used too much memory or crashed, and zan replaced it.
    WorkerReplaced = ("0604", Warning, "A pool worker was replaced"),
    /// The worker pool cannot start its workers within the memory limit.
    PoolMemory = ("0605", Error, "The worker pool cannot start its workers within the memory limit"),
    /// The editor extension expects a `dump-state` schema that zan does not know.
    /// Reserved; zan does not give it yet.
    DumpStateSchema = ("0606", Warning, "The editor expects a dump-state schema that zan does not know"),

    /// The first worker of the pool did not start, or it cannot load the
    /// imports.
    PoolStart = ("0607", Error, "The worker pool did not start"),

    /// An internal error. This is a bug in zan.
    Internal = ("0901", Error, "zan hit an internal error"),
    /// A toolchain program gave output that zan cannot read.
    ToolOutput = ("0902", Error, "A toolchain program gave output that zan cannot read"),
    /// An invariant check failed in the store or in `.lake/zan`.
    Invariant = ("0903", Error, "An invariant check failed"),
}

impl Code {
    /// The family of the code.
    pub const fn family(self) -> Family {
        match self.number() / 100 {
            1 => Family::Network,
            2 => Family::Build,
            3 => Family::Project,
            4 => Family::Resolution,
            5 => Family::Toolchain,
            6 => Family::Editor,
            _ => Family::Internal,
        }
    }

    /// The URL of the documentation page for the code.
    pub fn url(self) -> String {
        format!("https://zan.tamnd.com/docs/errors/{}", self.as_str())
    }
}

impl fmt::Display for Code {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The error for a string that is not a known code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnknownCode(pub String);

impl fmt::Display for UnknownCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "`{}` is not a zan error code", self.0)
    }
}

impl std::error::Error for UnknownCode {}

impl FromStr for Code {
    type Err = UnknownCode;

    /// Parse `Z0201`, `z0201` or `0201`.
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let digits = s
            .strip_prefix('Z')
            .or_else(|| s.strip_prefix('z'))
            .unwrap_or(s);
        if digits.len() == 4
            && digits.bytes().all(|b| b.is_ascii_digit())
            && let Ok(n) = digits.parse::<u16>()
            && let Some(code) = Code::ALL.iter().find(|c| c.number() == n)
        {
            return Ok(*code);
        }
        Err(UnknownCode(s.to_owned()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_are_sorted_and_unique() {
        for pair in Code::ALL.windows(2) {
            assert!(
                pair[0].number() < pair[1].number(),
                "{} must come before {}",
                pair[0],
                pair[1]
            );
        }
    }

    #[test]
    fn text_form_is_z_and_four_digits() {
        for code in Code::ALL {
            let s = code.as_str();
            assert_eq!(s.len(), 5, "{s}");
            assert!(s.starts_with('Z'), "{s}");
            assert_eq!(s[1..].parse::<u16>().ok(), Some(code.number()));
        }
    }

    #[test]
    fn parse_round_trips() {
        for code in Code::ALL {
            assert_eq!(code.as_str().parse::<Code>(), Ok(*code));
            assert_eq!(code.as_str().to_lowercase().parse::<Code>(), Ok(*code));
            assert_eq!(code.as_str()[1..].parse::<Code>(), Ok(*code));
        }
        assert!("Z0000".parse::<Code>().is_err());
        assert!("Z201".parse::<Code>().is_err());
        assert!("Z+201".parse::<Code>().is_err());
        assert!("".parse::<Code>().is_err());
    }

    #[test]
    fn families_follow_numbers() {
        assert_eq!(Code::OfflineMissing.family(), Family::Network);
        assert_eq!(Code::RefuseBuild.family(), Family::Build);
        assert_eq!(Code::NoProject.family(), Family::Project);
        assert_eq!(Code::NoSolution.family(), Family::Resolution);
        assert_eq!(Code::LinkFallback.family(), Family::Toolchain);
        assert_eq!(Code::SetupNeedsBuild.family(), Family::Editor);
        assert_eq!(Code::Internal.family(), Family::Internal);
    }

    #[test]
    fn summaries_follow_the_style_guide() {
        for code in Code::ALL {
            let s = code.summary();
            assert!(!s.ends_with('.'), "{code}: no trailing period");
            assert!(!s.contains('\u{2014}'), "{code}: no em dash");
            let first_word = s.split(' ').next().unwrap();
            let names = [
                "zan",
                "git",
                "lakefile.toml",
                "lakefile.lean",
                "lake-manifest.json",
                "lean-toolchain",
            ];
            assert!(
                first_word.starts_with(char::is_uppercase) || names.contains(&first_word),
                "{code}: starts with a capital letter or a program or file name"
            );
        }
    }

    #[test]
    fn url_uses_the_docs_site() {
        assert_eq!(
            Code::RefuseBuild.url(),
            "https://zan.tamnd.com/docs/errors/Z0201"
        );
    }
}
