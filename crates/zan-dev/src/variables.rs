//! The environment variables of zan that are not in the global options.

/// A variable for users.
pub(crate) struct Variable {
    pub(crate) name: &'static str,
    /// The value: `0`, `1`, or what it is in capital letters.
    pub(crate) value: &'static str,
    /// The option that does the same.
    pub(crate) option: Option<&'static str>,
    pub(crate) help: &'static str,
}

/// A variable that no option of clap names.
const fn variable(name: &'static str, value: &'static str, help: &'static str) -> Variable {
    Variable {
        name,
        value,
        option: None,
        help,
    }
}

impl Variable {
    const fn or(mut self, option: &'static str) -> Self {
        self.option = Some(option);
        self
    }
}

/// The variables for users. The variables of the global options come from
/// the options.
pub(crate) const VARIABLES: &[Variable] = &[
    variable(
        "ZAN_ALLOW_BUILD",
        "LIST",
        "Let a build compile these libraries when their build files are not in the Mathlib download, for example `mathlib,aesop`. `all` means every library",
    )
    .or("--allow-build"),
    variable(
        "ZAN_BUILD_ENGINE",
        "ENGINE",
        "What builds the modules: `lake`, or the previews `auto` and `native`",
    )
    .or("--engine"),
    variable(
        "ZAN_BUILD_GATE",
        "0",
        "Do not check a build before it starts, so that Lake compiles whatever it must",
    ),
    variable("ZAN_CONFIG_DIR", "DIR", "The folder with your settings"),
    variable(
        "ZAN_GITHUB_TOKEN",
        "TOKEN",
        "The token for requests to GitHub, which allows more of them. Without it, zan uses `GITHUB_TOKEN`",
    ),
    variable(
        "ZAN_HOME",
        "DIR",
        "The folder with the data of zan, such as its list of projects",
    ),
    variable(
        "ZAN_HTTP_TIMEOUT",
        "SECONDS",
        "How long to wait for a server that does not answer. The default is 30",
    ),
    variable(
        "ZAN_INSTALLER_DOWNLOAD_URL",
        "URL",
        "Where `zan self update` gets a new zan, in place of GitHub",
    ),
    variable(
        "ZAN_LEANTAR",
        "toolchain",
        "Unpack the Mathlib download with the `leantar` program that comes with Lean, not with the faster one of zan",
    ),
    variable(
        "ZAN_LEANTAR_URL",
        "URL",
        "Where zan gets its own `leantar`, in place of GitHub",
    ),
    variable(
        "ZAN_LOCK_TIMEOUT",
        "TIME",
        "How long to wait when another zan uses the same files, for example `90s` or `30m`. A number alone is in seconds, and `0` means do not wait. The default is `10m`",
    ),
    variable(
        "ZAN_NO_OVERRIDE_NOTICE",
        "1",
        "Do not say that the version of Lean comes from an override of this folder",
    ),
    variable(
        "ZAN_NO_SYNC",
        "1",
        "Do not wait until the disk has written an installed Lean. Only for a computer that you throw away after the job",
    ),
    variable(
        "ZAN_OBJECT_CACHE",
        "0",
        "Compile the C files of libraries again in each project",
    ),
    variable(
        "ZAN_QUIET",
        "NUMBER",
        "Write less output. `1` is `-q`, and `2` is `-qq`",
    )
    .or("--quiet"),
    variable(
        "ZAN_RELEASES_URL",
        "URL",
        "Where `zan self update` finds the list of releases, in place of GitHub",
    ),
    variable(
        "ZAN_RELEASE_KEY",
        "KEY",
        "The public key of the releases at `ZAN_INSTALLER_DOWNLOAD_URL`, if you build and sign zan yourself",
    ),
    variable(
        "ZAN_SHARED_PACKAGES",
        "DIR",
        "Use Mathlib and the other libraries of this project when it has the same version of Lean and the same commits",
    ),
    variable(
        "ZAN_TOOLCHAIN",
        "TOOLCHAIN",
        "Use this version of Lean, whatever the project says",
    )
    .or("--toolchain"),
    variable(
        "ZAN_TRACE_INDEX",
        "0",
        "Do not keep what zan read in the `.lake` folder of the project. The next build then starts more slowly",
    )
    .or("--no-index"),
    variable(
        "ZAN_VERBOSE",
        "NUMBER",
        "Write more output. `1` is `-v`, and `3` is `-vvv`",
    )
    .or("--verbose"),
];

/// The variables that are not for users, and why. They can change in each
/// release.
#[cfg(test)]
pub(crate) const INTERNAL: &[(&str, &str)] = &[
    ("ZAN_BUILD_COMMIT", "set when a release is built"),
    ("ZAN_CONFIG_FILE", "its option has no effect yet"),
    ("ZAN_CRATE_LIST", "set when a release is built"),
    ("ZAN_DEBUG_SETUP_FILE", "for tests of `lake setup-file`"),
    ("ZAN_NO_CONFIG", "its option has no effect yet"),
    ("ZAN_PATH_DIR", "from zan to its own PowerShell script"),
    ("ZAN_PREVIEW", "its option has no effect yet"),
    ("ZAN_PROBE_TOOLCHAIN", "for a test"),
    ("ZAN_REFRESH", "its option has no effect yet"),
    ("ZAN_SETUP_FILE_NATIVE", "for tests of `lake setup-file`"),
    ("ZAN_TEST_CATALOGUE", "for tests of `zan pack`"),
    (
        "ZAN_TEST_CRASH_POINT",
        "for the stress test, in debug builds",
    ),
    ("ZAN_TLS_NO_REVOCATION", "its option has no effect yet"),
];
