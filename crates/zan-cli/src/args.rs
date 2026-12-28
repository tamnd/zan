//! The clap definitions of all commands and options.
//!
//! This file is the one source for the help text, the CLI reference on the
//! website and the shell completions. Keep the text in plain English: short
//! sentences, one idea in each sentence, and the active voice.

use std::ffi::OsString;
use std::num::{NonZeroU64, NonZeroUsize};
use std::path::PathBuf;

use clap::{Args, Parser, Subcommand, ValueEnum};

use crate::unavailable::Unavailable;
use crate::value::{FlagParser, MemLimit, Mirror, MirrorList, env_flag};

/// An extremely fast Lean toolchain and package manager.
#[derive(Debug, Parser)]
#[command(
    name = "zan",
    version,
    disable_help_subcommand = true,
    subcommand_required = true,
    arg_required_else_help = true,
    max_term_width = 100
)]
pub struct Cli {
    /// The command to run.
    #[command(subcommand)]
    pub command: Command,

    /// The options for all commands.
    #[command(flatten)]
    pub global: GlobalArgs,

    /// The options with no effect that the user gave. [`crate::parse`]
    /// fills this.
    #[arg(skip)]
    pub unavailable: Unavailable,
}

/// The value of `--color`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum ColorArg {
    /// Use colour when the output is a terminal.
    Auto,
    /// Always use colour.
    Always,
    /// Never use colour.
    Never,
}

/// The value of `--link-mode`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum LinkModeArg {
    /// Copy-on-write clones of a tree in the store, for the build files of Mathlib on Linux and macOS.
    Clone,
    /// Hard links to one copy in the store, for the build files of Mathlib on Linux.
    Hardlink,
    /// zan unpacks the files into the project, and copies the files that a tree linked.
    Copy,
    /// No effect in this version: zan unpacks the files into the project.
    Symlink,
}

/// The value of `--resolver`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, ValueEnum)]
pub enum ResolverArg {
    /// Take the revisions that `lake update` takes.
    #[default]
    Lake,
    /// Search for revisions that fit all the direct dependencies, and
    /// explain a conflict. This is a preview and can change.
    Pubgrub,
}

/// The options for all commands. Each option also has an environment variable.
///
/// The options in [`NOT_AVAILABLE`](crate::NOT_AVAILABLE) have no effect yet.
#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Clone, Default, Args)]
#[command(next_help_heading = "Global options")]
pub struct GlobalArgs {
    /// Write less output. Use `-qq` to write errors only.
    #[arg(short, long, global = true, action = clap::ArgAction::Count, conflicts_with = "verbose")]
    pub quiet: u8,

    /// Write more output. Use `-vv` and `-vvv` for more detail.
    #[arg(short, long, global = true, action = clap::ArgAction::Count)]
    pub verbose: u8,

    /// Control the use of colour.
    #[arg(long, global = true, value_name = "WHEN", env = "ZAN_COLOR")]
    pub color: Option<ColorArg>,

    /// Do not show progress bars.
    #[arg(long, global = true, env = "ZAN_NO_PROGRESS", value_parser = FlagParser)]
    pub no_progress: bool,

    /// Write one JSON event on each line of stdout.
    #[arg(long, global = true, env = "ZAN_JSON", value_parser = FlagParser)]
    pub json: bool,

    /// Do not use the network. Fail if the operation needs data that is not in the store.
    ///
    /// zan and its git make no connection. zan cannot stop the network use
    /// of a program that you run through a proxy, for example `lake build`.
    #[arg(long, global = true, env = "ZAN_OFFLINE", value_parser = FlagParser)]
    pub offline: bool,

    /// Fail if the command must change the manifest or `lean-toolchain`.
    #[arg(long, global = true, env = "ZAN_LOCKED", value_parser = FlagParser)]
    pub locked: bool,

    /// Use the manifest as it is. Do not check if it is current, and never
    /// write it.
    #[arg(long, global = true, env = "ZAN_FROZEN", value_parser = FlagParser)]
    pub frozen: bool,

    /// Get cached indexes and remote metadata again.
    #[arg(long, global = true, env = "ZAN_REFRESH", value_parser = FlagParser)]
    pub refresh: bool,

    /// Run as if zan started in this directory.
    #[arg(short = 'C', long, global = true, value_name = "DIR")]
    pub directory: Option<PathBuf>,

    /// Use the project in this directory.
    #[arg(long, global = true, value_name = "DIR", env = "ZAN_PROJECT")]
    pub project: Option<PathBuf>,

    /// Use this toolchain for this command. `+<toolchain>` before the command does the same.
    ///
    /// `ZAN_TOOLCHAIN` and `ELAN_TOOLCHAIN` also select a toolchain, after
    /// this option and before the files of the project.
    #[arg(long, global = true, value_name = "TOOLCHAIN")]
    pub toolchain: Option<String>,

    /// The location of the store.
    #[arg(long, global = true, value_name = "DIR", env = "ZAN_CACHE_DIR")]
    pub cache_dir: Option<PathBuf>,

    /// How `zan cache get` puts the Mathlib build files into a project.
    ///
    /// With no mode, zan clones the files from a tree in the store if the
    /// store and the project are on XFS or btrfs, and unpacks them in all
    /// other cases. `clone` clones them on each file system that can, for
    /// example APFS. `hardlink` links them from the store, only on Linux.
    /// `copy` unpacks the files into the project and does not clone. It
    /// also replaces each linked build file of the project by its own
    /// copy, also with `--needed` or a list of modules. On Windows zan
    /// does not clone or link, and a note says so.
    #[arg(long, global = true, value_name = "MODE", env = "ZAN_LINK_MODE")]
    pub link_mode: Option<LinkModeArg>,

    /// The number of threads of `zan cache verify`, and for `zan build` about
    /// the number of Lean processes at the same time.
    ///
    /// For `zan cache verify` the default is the number of CPUs. `zan build`
    /// gives N to Lake as `LEAN_NUM_THREADS`, and the programs that Lake
    /// starts get it too. Without this option, Lake and the engine of zan
    /// use `LEAN_NUM_THREADS` if it is set, else the number of CPUs. The
    /// other commands do not use this option.
    #[arg(short, long, global = true, value_name = "N", env = "ZAN_JOBS")]
    pub jobs: Option<NonZeroUsize>,

    /// The memory that the Lean processes can use, for example `16GiB` or `80%`.
    ///
    /// The build engine of zan (`--engine native`) starts another process
    /// only when there is memory for it. `zan pool` shares the memory
    /// between its workers. A percentage is of the memory that is free. The
    /// default is `80%`. Lake has no such limit: use `--jobs`.
    #[arg(long, global = true, value_name = "SIZE", env = "ZAN_MEM")]
    pub mem: Option<MemLimit>,

    /// Get data from a mirror in place of its server, for example `toolchains=https://mirror.example/lean`.
    ///
    /// The name is `toolchains`, `reservoir`, `mathlib-cache`, `leantar`, or
    /// the start of an upstream URL, for example `https://github.com=https://git.example`.
    /// This does not cover ssh remotes such as `git@github.com:a/b`: for
    /// them, give `ssh://github.com=URL` too. zan then asks only the mirror.
    /// Put `;` between two mirrors, or give the option again.
    #[arg(long, global = true, value_name = "NAME=URL", env = "ZAN_MIRROR")]
    pub mirror: Vec<MirrorList>,

    /// Use the TLS stack and the certificates of the operating system.
    #[arg(long, global = true, env = "ZAN_NATIVE_TLS", value_parser = FlagParser)]
    pub native_tls: bool,

    /// A file with more CA certificates, for example for a company proxy.
    #[arg(long, global = true, value_name = "FILE", env = "ZAN_CA_BUNDLE")]
    pub cert: Option<PathBuf>,

    /// Windows only: do not check if certificates are revoked.
    #[arg(long, global = true, env = "ZAN_TLS_NO_REVOCATION", value_parser = FlagParser)]
    pub no_revocation_check: bool,

    /// Turn on all preview features.
    #[arg(long, global = true, env = "ZAN_PREVIEW", value_parser = FlagParser)]
    pub preview: bool,

    /// Turn on these preview features.
    #[arg(long, global = true, value_name = "LIST", value_delimiter = ',')]
    pub preview_features: Vec<String>,

    /// Use this settings file and do not look for other settings files.
    #[arg(long, global = true, value_name = "PATH", env = "ZAN_CONFIG_FILE")]
    pub config_file: Option<PathBuf>,

    /// Ignore all `zan.toml` files.
    #[arg(long, global = true, env = "ZAN_NO_CONFIG", value_parser = FlagParser)]
    pub no_config: bool,

    /// Evaluate `lakefile.lean` again, also when zan thinks that it is current.
    #[arg(short = 'R', long, global = true)]
    pub reconfigure: bool,

    /// Write the settings and the source of each value, then stop.
    #[arg(long, global = true)]
    pub show_settings: bool,
}

impl GlobalArgs {
    /// The mirrors of all `--mirror` options, or of `ZAN_MIRROR`.
    pub fn mirrors(&self) -> impl Iterator<Item = &Mirror> {
        self.mirror.iter().flat_map(|list| &list.0)
    }

    /// The global options that the environment sets: `ZAN_OFFLINE`,
    /// `ZAN_MIRROR`, `ZAN_NATIVE_TLS` and `ZAN_CA_BUNDLE`. The proxies use
    /// this, because they give all arguments to the tool and parse no
    /// options.
    pub fn from_env() -> Self {
        Self {
            offline: env_flag("ZAN_OFFLINE"),
            mirror: std::env::var_os("ZAN_MIRROR")
                .map(|value| MirrorList::from_env_text(&value.to_string_lossy()))
                .into_iter()
                .collect(),
            native_tls: env_flag("ZAN_NATIVE_TLS"),
            cert: std::env::var_os("ZAN_CA_BUNDLE")
                .filter(|value| !value.is_empty())
                .map(PathBuf::from),
            ..Self::default()
        }
    }
}

/// All commands.
#[derive(Debug, Subcommand)]
pub enum Command {
    // Projects
    /// Create a new project.
    New(NewArgs),
    /// Make a directory a project.
    Init(InitArgs),
    /// Add dependencies to the lakefile and the manifest.
    Add(AddArgs),
    /// Remove dependencies.
    Remove(PackagesArgs),
    /// Update dependency pins within their requirements.
    Update(UpdateArgs),
    /// Move to a newer Mathlib and toolchain together, and show a report.
    Upgrade(UpgradeArgs),
    /// Make `.lake` agree with the manifest: sources, artifacts and toolchain.
    Sync(SyncArgs),
    /// Resolve the manifest again, and do not change `.lake`.
    Lock(LockArgs),
    /// Show the dependency tree.
    Tree(TreeArgs),
    /// Change the workspace.
    #[command(subcommand)]
    Workspace(WorkspaceCommand),
    /// Change the lakefile.
    #[command(subcommand)]
    Lakefile(LakefileCommand),
    /// Tell why a package or a module is in the graph.
    Why(WhyArgs),
    /// List dependencies that have newer versions.
    Outdated,
    /// Copy the sources of the Git packages into the project, and build from the copies.
    ///
    /// The copies are plain files that you can commit. After that, a build
    /// needs no network and no Git for the packages, with zan and also with
    /// Lake. `lake-manifest.json` does not change.
    ///
    /// Run the command again after each update: it copies only the packages
    /// with a new commit, and removes the ones that the project does not
    /// need now. It never replaces a copy that you edited.
    ///
    /// Lake reads the places of the copies from
    /// `.lake/package-overrides.json`. Git ignores `.lake`, so run
    /// `zan vendor` once in each new clone of the project. To go back to the
    /// Git packages, remove this file and the directory.
    ///
    /// The Lean toolchain and the build files of Mathlib are not in the
    /// copies. For these, use `zan pack`.
    Vendor(VendorArgs),
    /// Write one file with all that a computer with no network needs to open the project, or load it there.
    ///
    /// The bundle has the Git packages at their pins, the Lean toolchain
    /// for each platform, zan, and the build files of Mathlib. It has no
    /// file of the project itself: copy the project in the usual way. On
    /// the other computer, run `zan pack import FILE`, then
    /// `zan sync --offline` in the project.
    ///
    /// The bundle is a tar file. On a computer with no zan, take zan out of
    /// it first, with the `tar` that Linux, macOS and Windows have:
    /// `tar -xf FILE zan/linux-x86_64/zan`. The other names are
    /// `zan/macos-aarch64/zan` and `zan/windows-x86_64/zan.exe`.
    ///
    /// This zan and the build files are only as trustworthy as the person
    /// who made the bundle. zan prints a bundle id on both sides. Compare
    /// the two, and send the id in another way than the bundle.
    ///
    /// The URL of each Git package is in the bundle, so the receiver can
    /// see the name of a private server.
    Pack(PackArgs),
    /// Write files for other build systems.
    #[command(subcommand)]
    Export(ExportCommand),
    /// Check the project, build it, run its tests, and push the tag of its
    /// version.
    ///
    /// The version of a Lean package is a Git tag: version 1.2.0 of the
    /// lakefile gets the tag `v1.2.0`. Reservoir finds the tags of public
    /// repositories on GitHub by itself, so there is nothing to upload.
    /// zan asks you before it pushes the tag.
    Publish(PublishArgs),

    // Building and running
    /// Plan the build, check that no cached dependency compiles, then run `lake build`.
    ///
    /// With `--offline`, zan and the git of Lake use no network, but a
    /// script in a lakefile can still use it.
    Build(BuildArgs),
    // More facts about the trace index, which the help leaves out: up to 8
    // kept answers lie beside it (`.lake/zan-trace-index-answer-*`). For
    // all of Mathlib the index is about 14.9 MB. With them, a plan computes
    // only the modules whose files changed. `lake clean` deletes only
    // `.lake/build` and keeps them, and that is safe. With `--frozen` or a
    // project that zan cannot write, zan reads the index but writes none.
    // FUSE file systems also get no index.
    /// Show what a build would do, and do not do it.
    ///
    /// zan keeps a trace index in `.lake/zan-trace-index` of the root
    /// package, and its kept answers beside it. You may delete these files,
    /// or all of `.lake`, at any time. On network file systems, zan uses
    /// no index. `--no-index` or `ZAN_TRACE_INDEX=0` turns it off.
    Plan(TargetsArgs),
    /// Tell which input of a module is different from the last build.
    WhyRebuild(WhyRebuildArgs),
    /// Build the targets again each time a source file changes (preview).
    ///
    /// Each round plans the build, checks it with the build gate, and
    /// runs `lake build TARGETS`, as `zan build` does. A change while Lake
    /// runs stops Lake and its `lean` processes. Press Ctrl-C to stop.
    ///
    /// zan watches the files under the project root. It does not watch a
    /// package by path outside the root, or a directory behind a link.
    Watch(WatchArgs),
    /// Build an executable of the project and run it.
    ///
    /// The program runs in the current directory, with the environment of
    /// the project. All after its name goes to the program, so the options
    /// of zan come before the name.
    #[command(visible_alias = "exe")]
    Run(RunArgs),
    /// Check the build of the test driver, then run `lake test`.
    ///
    /// The exit code is the one of Lake. If the driver is an executable or
    /// a library, zan plans its build and checks it as `zan build` does.
    /// zan does not know what a script driver builds, so it does not check
    /// that.
    ///
    /// Lake has one test driver. To add more, put `drivers = ["NAME",
    /// "PKG/NAME"]` in the table `[test]` of the zan.toml next to the
    /// lakefile. Each one is a script, an executable or a library. zan
    /// runs the driver of Lake first, then these. If one fails, the others
    /// still run, and the exit code is that of the first one that failed.
    /// `lake test` does not read this setting.
    Test(TestArgs),
    /// Check the build of the default targets, then run `lake check`.
    ///
    /// `lake check` builds the project in a sandbox and checks its proofs
    /// with the checkers of the toolchain. The exit code is the one of
    /// Lake. A Lean with no `lake check` gives an error.
    ///
    /// Lake needs a lake-manifest.json here. If the project has none, run
    /// `lake build` there first.
    ///
    /// Options of zan come first. zan gives all from the first other
    /// argument on to Lake, for example `--paranoid`. `lake check --help`
    /// shows the options of Lake. With `--json`, stdout has only the report
    /// of Lake.
    ///
    /// zan does not run a lakefile here, because only the sandbox of Lake
    /// can do that safely. It uses what an earlier command, such as `zan
    /// build`, saved. With nothing saved, it does not check the build.
    Check(LakeArgs),
    /// Check the build of the linters, then run `lake lint`.
    ///
    /// The exit code is the one of Lake. zan checks the build of the lint
    /// driver, and that of the modules for the linters of Lake. zan does
    /// not know what a script driver builds, so it does not check that.
    ///
    /// Options of zan come first. zan gives all from the first other
    /// argument on to Lake, for example `--builtin-lint` or `-- ARGS`.
    /// `lake lint --help` shows the options of Lake.
    Lint(LakeArgs),
    /// Format the sources with the formatter for the toolchain.
    Fmt,
    /// Write the Lean environment of the project, or run a command in it.
    Env(EnvArgs),
    /// Remove the build outputs of this project. Shared data stays.
    Clean(CleanArgs),

    // Toolchains
    /// Install, list and remove toolchains.
    #[command(subcommand)]
    Toolchain(ToolchainCommand),

    // Caches and the store
    /// Download, upload and manage build artifacts.
    #[command(subcommand)]
    Cache(CacheCommand),
    /// Remove toolchains, Mathlib archives and other store data that no
    /// project uses.
    Gc(GcArgs),

    // Tools and fleets
    /// Run and install tools for the active toolchain.
    #[command(subcommand)]
    Tool(ToolCommand),
    /// Run many Lean commands on workers that have their imports loaded.
    ///
    /// Each worker is a process of the REPL of leanprover-community. zan
    /// builds the REPL for the toolchain of the project at the first use.
    /// The pool reads the messages of the REPL from stdin, and writes the
    /// answers to stdout. A worker that needs too long or too much memory
    /// starts again, and the others go on.
    ///
    /// Give each request an `id` to get the answers as soon as they are
    /// ready. `timeout` in a request is its time in seconds.
    #[command(
        after_help = "Example:\n  echo '{\"cmd\": \"import Mathlib\\n#eval 1 + 1\"}' | zan pool --import Mathlib"
    )]
    Pool(PoolArgs),
    /// Run the Lean language server.
    Serve(PassArgs),

    // Self
    /// Update, install or remove zan.
    #[command(subcommand, name = "self")]
    Zan(SelfCommand),
    /// Give the names that `zan self install --as-elan` took back to elan.
    #[command(subcommand)]
    Elan(ElanCommand),
    /// Find problems in the environment and show how to fix them.
    Doctor(DoctorArgs),
    /// Write a shell completion script to stdout.
    GenerateShellCompletion(CompletionArgs),
    /// Show help for a command, an error code or a topic.
    Help(HelpArgs),
}

/// The template of a new project.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Template {
    /// A package with a library and an executable.
    Std,
    /// A library.
    Lib,
    /// An executable.
    Exe,
    /// A library that depends on Mathlib, with the Mathlib linters.
    Math,
    /// A library that depends on Mathlib, with fewer linters.
    MathLax,
}

/// Arguments of `zan new`.
#[derive(Debug, Args)]
pub struct NewArgs {
    /// The directory of the new project.
    pub path: PathBuf,
    /// The project template.
    #[arg(long, value_enum)]
    pub template: Option<Template>,
    /// Add Mathlib as a dependency, at this revision if one is given: a
    /// tag, a branch or the full hash of a commit. The project then uses
    /// the Lean version of that Mathlib, unless you give a toolchain.
    #[arg(long, value_name = "REV", num_args = 0..=1, require_equals = true, default_missing_value = "")]
    pub mathlib: Option<String>,
    /// Write `lakefile.lean` and not `lakefile.toml`.
    #[arg(long)]
    pub lean: bool,
    /// Do not get the build files of Mathlib. Get them before
    /// `lake build`, or Lake builds Mathlib from source, and that takes
    /// hours. For only the modules that you use, add the imports to your
    /// files and run `zan cache get --needed`. For all of Mathlib, run
    /// `zan cache get`.
    #[arg(long)]
    pub no_artifacts: bool,
}

/// Arguments of `zan init`.
#[derive(Debug, Args)]
pub struct InitArgs {
    /// The directory. The default is the current directory.
    pub path: Option<PathBuf>,
    /// The project template.
    #[arg(long, value_enum)]
    pub template: Option<Template>,
    /// Add Mathlib as a dependency, at this revision if one is given: a
    /// tag, a branch or the full hash of a commit. The project then uses
    /// the Lean version of that Mathlib, unless you give a toolchain.
    #[arg(long, value_name = "REV", num_args = 0..=1, require_equals = true, default_missing_value = "")]
    pub mathlib: Option<String>,
    /// Write `lakefile.lean` and not `lakefile.toml`.
    #[arg(long)]
    pub lean: bool,
    /// Do not get the build files of Mathlib. Get them before
    /// `lake build`, or Lake builds Mathlib from source, and that takes
    /// hours. For only the modules that you use, add the imports to your
    /// files and run `zan cache get --needed`. For all of Mathlib, run
    /// `zan cache get`.
    #[arg(long)]
    pub no_artifacts: bool,
}

/// Arguments of `zan add`.
#[derive(Debug, Args)]
pub struct AddArgs {
    /// The packages, with an optional requirement: `<pkg>@<req>`.
    #[arg(required = true)]
    pub packages: Vec<String>,
    /// Get the package from this Git URL.
    #[arg(long, value_name = "URL", conflicts_with = "path")]
    pub git: Option<String>,
    /// The Git revision.
    #[arg(long, value_name = "REV")]
    pub rev: Option<String>,
    /// Use the package in this local directory.
    #[arg(long, value_name = "DIR")]
    pub path: Option<PathBuf>,
    /// The Reservoir scope of the package.
    #[arg(long, value_name = "SCOPE")]
    pub scope: Option<String>,
}

/// A list of packages.
#[derive(Debug, Args)]
pub struct PackagesArgs {
    /// The package names.
    #[arg(required = true)]
    pub packages: Vec<String>,
}

/// Arguments of `zan update`.
#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Args)]
pub struct UpdateArgs {
    /// The packages to update. The default is all the packages. A package
    /// that a dependency pins follows that pin, as in `lake update`.
    pub packages: Vec<String>,
    /// Also update the toolchain.
    #[arg(long)]
    pub toolchain_update: bool,
    /// Do not update the toolchain.
    #[arg(long, conflicts_with = "toolchain_update")]
    pub no_toolchain_update: bool,
    /// Show the changes, and do not write them.
    #[arg(long)]
    pub dry_run: bool,
    /// Give the same result and the same messages as `lake update`, with
    /// none of the checks and the change table of zan.
    #[arg(long)]
    pub lake_compat: bool,
    /// Do not run the `post_update` hooks of the packages.
    #[arg(long)]
    pub no_hooks: bool,
    /// Add each named package that a dependency pins to the lakefile,
    /// with the `inputRev` of that pin (or its commit if it has none).
    /// Then update the package to the newest commit of that revision.
    #[arg(long, requires = "packages", conflicts_with_all = ["lake_compat", "dry_run"])]
    pub promote: bool,
    /// How zan chooses the revisions.
    #[arg(long, value_enum, value_name = "NAME", default_value_t, conflicts_with_all = ["lake_compat", "promote"])]
    pub resolver: ResolverArg,
}

/// Arguments of `zan upgrade`.
#[derive(Debug, Args)]
pub struct UpgradeArgs {
    /// The package to upgrade. The default is Mathlib.
    pub package: Option<String>,
    /// Upgrade to this tag or revision.
    #[arg(long, value_name = "REV")]
    pub to: Option<String>,
    /// Show the changes, and do not write them.
    #[arg(long)]
    pub dry_run: bool,
    /// Do not build after the upgrade.
    #[arg(long)]
    pub no_build: bool,
}

/// Arguments of `zan sync`.
#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Args)]
pub struct SyncArgs {
    /// Do not download build artifacts.
    #[arg(long)]
    pub no_artifacts: bool,
    /// Do not install the toolchain.
    #[arg(long = "no-toolchain")]
    pub no_toolchain: bool,
    /// Change nothing and use no network. Exit with 1 if this machine does
    /// not have all that `zan sync --offline` needs.
    #[arg(long)]
    pub check: bool,
    /// With `--check`, also hash each file of the clones and compare it
    /// with the pin, and each build file from the Mathlib cache with its
    /// trace.
    #[arg(long, requires = "check")]
    pub hashes: bool,
}

/// Arguments of `zan lock`.
#[derive(Debug, Args)]
pub struct LockArgs {
    /// Change nothing. Exit with 1 if the manifest does not match the
    /// lakefile.
    #[arg(long, conflicts_with = "normalize")]
    pub check: bool,
    /// Write the manifest again in the format of Lake, and do not resolve.
    #[arg(long)]
    pub normalize: bool,
}

/// Arguments of `zan tree`.
#[derive(Debug, Args)]
pub struct TreeArgs {
    /// The maximum depth.
    #[arg(long, value_name = "N")]
    pub depth: Option<usize>,
    /// Show the packages that depend on this package.
    #[arg(long, value_name = "PKG")]
    pub invert: Option<String>,
    /// Show the toolchain of each package.
    #[arg(long = "toolchains")]
    pub show_toolchains: bool,
}

/// Subcommands of `zan workspace`.
#[derive(Debug, Subcommand)]
pub enum WorkspaceCommand {
    /// Add a member package to the workspace.
    Add {
        /// The directory of the member package.
        path: PathBuf,
    },
}

/// Subcommands of `zan lakefile`.
#[derive(Debug, Subcommand)]
pub enum LakefileCommand {
    /// Convert `lakefile.lean` to `lakefile.toml` if the conversion is possible.
    Translate,
}

/// Arguments of `zan why`.
#[derive(Debug, Args)]
pub struct WhyArgs {
    /// A package or a module name.
    pub name: String,
}

/// Arguments of `zan vendor`.
#[derive(Debug, Args)]
pub struct VendorArgs {
    /// The directory for the copies, inside the project. The default is the one in use, or `vendor`.
    pub dir: Option<PathBuf>,
    /// Compare the copies with the manifest, and change nothing. This uses no network.
    #[arg(long)]
    pub check: bool,
}

/// Arguments of `zan pack`.
#[derive(Debug, Args)]
#[command(args_conflicts_with_subcommands = true, subcommand_negates_reqs = true)]
pub struct PackArgs {
    /// Load a bundle, in place of writing one.
    #[command(subcommand)]
    pub command: Option<PackCommand>,
    /// The bundle file to write, for example `course.zanpack`.
    #[arg(required = true)]
    pub file: Option<PathBuf>,
    /// The computers that the bundle is for. The default is this computer.
    #[arg(long, value_enum, value_name = "LIST", value_delimiter = ',')]
    pub platform: Vec<PlatformArg>,
}

/// Subcommands of `zan pack`.
#[derive(Debug, Subcommand)]
pub enum PackCommand {
    /// Load a bundle into the store. This uses no network.
    ///
    /// zan checks the toolchain against its own catalogue, and Git checks
    /// each package against its commit. Nothing can prove that the build
    /// files of Mathlib come from its sources: they are only as
    /// trustworthy as the person who made the bundle. zan prints the bundle
    /// id first. Ask that person for the id, in another way than you got
    /// the bundle, and compare the two.
    ///
    /// zan never runs a program from the bundle.
    Import {
        /// The bundle file.
        file: PathBuf,
    },
}

/// The platforms for `--platform`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum PlatformArg {
    /// Linux on x86-64.
    #[value(name = "linux-x86_64")]
    LinuxX8664,
    /// Linux on ARM64.
    #[value(name = "linux-aarch64")]
    LinuxAarch64,
    /// macOS on Intel.
    #[value(name = "macos-x86_64")]
    MacosX8664,
    /// macOS on Apple silicon.
    #[value(name = "macos-aarch64")]
    MacosAarch64,
    /// Windows on x86-64.
    #[value(name = "windows-x86_64")]
    WindowsX8664,
}

/// Subcommands of `zan export`.
#[derive(Debug, Subcommand)]
pub enum ExportCommand {
    /// Write `zan.nix`, a file that builds the project with Nix.
    ///
    /// The file has the SHA-256 of the Lean toolchain, of zan, and of the
    /// packages with the build files of Mathlib, so a build with Nix gets
    /// the same files each time. Run `nix-build zan.nix`, or import the
    /// file from a flake. Write it again after each change of Lean or of a
    /// package.
    Nix(ExportNixArgs),
}

/// Arguments of `zan export nix`.
#[derive(Debug, Args)]
pub struct ExportNixArgs {
    /// The file to write.
    #[arg(long, value_name = "FILE", default_value = "zan.nix")]
    pub out: PathBuf,
    /// Check that the file is current, and do not write it.
    #[arg(long)]
    pub check: bool,
    /// Copy the packages and the build files of Mathlib into this new
    /// directory. The build in `zan.nix` runs this.
    #[arg(long, value_name = "DIR", hide = true, conflicts_with_all = ["out", "check"])]
    pub deps: Option<PathBuf>,
}

/// Arguments of `zan build`.
#[derive(Debug, Args)]
pub struct BuildArgs {
    /// The targets. The default is the default targets of the workspace.
    pub targets: Vec<String>,
    /// Let Lake compile these dependencies that should come from the cache.
    /// With no value, all of them. `ZAN_ALLOW_BUILD=all|PKG,...` does the
    /// same. For each build, add `allow-build = ["PKG"]` to the zan.toml
    /// next to the lakefile. `ZAN_BUILD_GATE=0` turns this check off, but
    /// Lake can then compile Mathlib for hours.
    #[arg(long, value_name = "PKG", num_args = 0.., value_delimiter = ',', require_equals = true)]
    pub allow_build: Option<Vec<String>>,
    /// Build all that does not need a module that failed. This is the default.
    #[arg(long, conflicts_with = "fail_fast")]
    pub keep_going: bool,
    /// Start no new module after the first one that fails. This needs Lean
    /// v4.35.0 or later.
    #[arg(long)]
    pub fail_fast: bool,
    /// Write a report of the time that each module took to
    /// `.lake/zan/timings.html`, and the data to `timings.json` next to it.
    #[arg(long)]
    pub timings: bool,
    #[command(flatten)]
    pub engine: EngineArgs,
}

/// The program that builds the modules in `zan build`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum EngineArg {
    /// zan builds the modules itself when it can. If not, Lake builds them.
    /// This is a preview.
    Auto,
    /// Lake builds the modules.
    Lake,
    /// The same as `auto`, but zan also says why Lake does a build, and
    /// looks at each module of a build that is up to date. This is a preview.
    Native,
}

/// The options of `zan build` and `zan run` for the engine.
#[derive(Debug, Clone, Copy, Args)]
pub struct EngineArgs {
    /// What builds the modules. The default is `lake`. With `auto`, a
    /// preview, zan builds them itself and writes the same files as Lake.
    /// Lake still does the builds that zan does not know. `ZAN_BUILD_ENGINE`
    /// does the same.
    #[arg(long, value_enum, value_name = "ENGINE")]
    pub engine: Option<EngineArg>,
    /// After a build with `--engine auto` or `--engine native`, ask Lake if
    /// it would build something again, and fail if it would.
    #[arg(long)]
    pub verify_with_lake: bool,
}

/// Arguments of `zan publish`.
#[derive(Debug, Args)]
pub struct PublishArgs {
    /// Do all the checks, the build and the tests, but push nothing.
    #[arg(long)]
    pub dry_run: bool,
    /// Do not build the project and do not run its tests.
    #[arg(long)]
    pub no_verify: bool,
    /// The Git remote that gets the tag. The default is the remote of the
    /// current branch, else `origin`.
    #[arg(long, value_name = "NAME")]
    pub remote: Option<String>,
    /// Push the tag and do not ask.
    #[arg(long, short = 'y')]
    pub yes: bool,
}

/// Arguments of `zan pool`.
#[derive(Debug, Args)]
pub struct PoolArgs {
    /// A module that each worker loads before its first command. You can
    /// give this more than once. A command with the same imports then
    /// starts at once.
    #[arg(long = "import", value_name = "MODULE", value_delimiter = ',')]
    pub imports: Vec<String>,
    /// The number of workers. The default is as many as the CPUs and the
    /// memory allow.
    #[arg(long, short = 'w', value_name = "N")]
    pub workers: Option<NonZeroUsize>,
    /// The threads of each worker. The default shares the CPUs between the
    /// workers.
    #[arg(long, value_name = "N")]
    pub threads_per_worker: Option<NonZeroUsize>,
    /// The time for one command in seconds. 0 is no limit.
    #[arg(long, value_name = "SECONDS", default_value_t = 60)]
    pub timeout: u64,
    /// The memory for one worker, for example `4GiB`. The memory of the
    /// `.olean` files does not count, because the workers share it. The
    /// default is an equal part of `--mem`.
    #[arg(long, value_name = "SIZE")]
    pub worker_mem: Option<MemLimit>,
    /// Start a worker again after this number of commands. The default is
    /// to do it only when the worker has grown.
    #[arg(long, value_name = "N")]
    pub max_requests: Option<NonZeroU64>,
    /// Take requests from a socket instead of stdin: `unix:PATH` or
    /// `tcp:127.0.0.1:PORT`. Each connection has its own environments.
    #[arg(long, value_name = "ADDRESS")]
    pub listen: Option<String>,
}

/// Arguments of `zan test`.
#[derive(Debug, Args)]
pub struct TestArgs {
    /// Run only these test drivers of the project. The default is all.
    #[arg(value_name = "DRIVER")]
    pub drivers: Vec<String>,
    /// Let Lake compile these dependencies that should come from the cache.
    /// With no value, all of them. This is the same as for `zan build`.
    #[arg(long, value_name = "PKG", num_args = 0.., value_delimiter = ',', require_equals = true)]
    pub allow_build: Option<Vec<String>>,
    /// The arguments for each driver. A library takes none.
    #[arg(last = true)]
    pub args: Vec<String>,
}

/// Arguments of `zan lint` and `zan check`.
#[derive(Debug, Args)]
pub struct LakeArgs {
    /// Let Lake compile these dependencies that should come from the cache.
    /// With no value, all of them. This is the same as for `zan build`.
    #[arg(long, value_name = "PKG", num_args = 0.., value_delimiter = ',', require_equals = true)]
    pub allow_build: Option<Vec<String>>,
    /// The arguments for Lake.
    #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
    pub args: Vec<String>,
}

impl LakeArgs {
    /// Put back a `--` that is the first argument for Lake: clap takes it
    /// away. `line` is the command line, which ends with the arguments.
    pub(crate) fn keep_escape(&mut self, line: &[std::ffi::OsString]) {
        let before = line.len().checked_sub(self.args.len() + 1);
        if before.is_some_and(|at| line[at] == "--") {
            self.args.insert(0, "--".to_owned());
        }
    }
}

/// A list of targets.
#[derive(Debug, Args)]
pub struct TargetsArgs {
    /// The targets.
    pub targets: Vec<String>,

    /// Do not use the trace index in `.lake/zan-trace-index`. Compute the
    /// trace of each module from its files.
    ///
    /// `ZAN_TRACE_INDEX=0` does the same.
    #[arg(long)]
    pub no_index: bool,
}

/// Arguments of `zan why-rebuild`.
#[derive(Debug, Args)]
pub struct WhyRebuildArgs {
    /// The module name.
    pub module: String,
}

/// Arguments of `zan watch`.
#[derive(Debug, Args)]
pub struct WatchArgs {
    /// The targets.
    pub targets: Vec<String>,
    /// The time to wait after the last change before a new round, in
    /// milliseconds. The default is 50.
    #[arg(long, value_name = "MS")]
    pub debounce: Option<u64>,
}

/// Arguments of `zan run`.
#[derive(Debug, Args)]
#[command(
    override_usage = "zan run [OPTIONS] [NAME] [ARGS]...\n       zan run [OPTIONS] -- [ARGS]..."
)]
pub struct RunArgs {
    /// The executable, then its arguments. With no name, zan runs the only
    /// executable of the project. `PACKAGE/NAME` is one of a dependency.
    #[arg(value_name = "NAME", trailing_var_arg = true)]
    words: Vec<OsString>,
    /// The executable of the command line.
    #[arg(skip)]
    pub name: Option<String>,
    /// The arguments for the executable.
    #[arg(skip)]
    pub args: Vec<OsString>,
    /// Let Lake compile these dependencies that should come from the cache.
    /// With no value, all of them. This is the same as for `zan build`.
    #[arg(long, value_name = "PKG", num_args = 0.., value_delimiter = ',', require_equals = true)]
    pub allow_build: Option<Vec<String>>,
    #[command(flatten)]
    pub engine: EngineArgs,
}

impl RunArgs {
    /// Split the words into the name and the arguments. `line` is the
    /// command line, which ends with the words.
    ///
    /// clap takes away a `--` before the first word. Then there is no name.
    /// One `--` directly after the name is not for the executable.
    pub(crate) fn split(&mut self, line: &[OsString]) {
        let mut words = std::mem::take(&mut self.words);
        let before = line.len().checked_sub(words.len() + 1);
        if !words.is_empty() && before.is_none_or(|at| line[at] != "--") {
            self.name = Some(words.remove(0).to_string_lossy().into_owned());
            if words.first().is_some_and(|word| word == "--") {
                words.remove(0);
            }
        }
        self.args = words;
    }
}

/// Arguments that go to another program with no change.
#[derive(Debug, Args)]
pub struct PassArgs {
    /// The arguments.
    #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
    pub args: Vec<String>,
}

/// Arguments of `zan env`.
#[derive(Debug, Args)]
pub struct EnvArgs {
    /// The command to run. With no command, zan writes the environment.
    #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
    pub command: Vec<String>,
}

/// Arguments of `zan clean`.
#[derive(Debug, Args)]
pub struct CleanArgs {
    /// Show what zan would remove, and do not remove it.
    #[arg(long)]
    pub dry_run: bool,
    /// Also remove the dependency trees in `.lake/packages`.
    #[arg(long)]
    pub deps: bool,
}

/// Subcommands of `zan toolchain`.
#[derive(Debug, Subcommand)]
pub enum ToolchainCommand {
    /// Install toolchains.
    Install {
        /// The toolchain names, for example `stable` or `v4.21.0`.
        #[arg(required = true)]
        toolchains: Vec<String>,
    },
    /// List the installed and the available toolchains.
    List,
    /// Remove toolchains.
    Uninstall {
        /// The toolchain names.
        #[arg(required = true)]
        toolchains: Vec<String>,
    },
    /// Write `lean-toolchain` for this project.
    Pin {
        /// The toolchain name. A channel such as `stable` is written as the
        /// release it names today, unless `--channel` is given.
        #[arg(required_unless_present = "unset")]
        toolchain: Option<String>,
        /// Set a directory override, as `elan override set` does, and do not
        /// write `lean-toolchain`.
        #[arg(long = "override")]
        set_override: bool,
        /// The directory of the override. The default is the current
        /// directory.
        #[arg(long, requires = "set_override")]
        path: Option<PathBuf>,
        /// Remove the override, as `elan override unset` does.
        #[arg(long, requires = "set_override", conflicts_with = "toolchain")]
        unset: bool,
        /// Write a channel such as `stable` as it is. The project then uses
        /// a new release when the channel moves.
        #[arg(long)]
        channel: bool,
    },
    /// Set the default toolchain.
    Default {
        /// The toolchain name, or `none` to remove the default.
        toolchain: String,
    },
    /// Write the path of a program in the active toolchain.
    Which {
        /// The program name, for example `lean`.
        tool: String,
    },
    /// Show the active toolchain and the reason for it.
    Show,
    /// Use the toolchains that elan installed, without a copy of the data.
    ImportElan,
    /// Keep a toolchain when `zan gc` runs.
    Keep {
        /// The toolchain name.
        toolchain: String,
        /// Remove the mark.
        #[arg(long)]
        unset: bool,
    },
}

/// Subcommands of `zan cache`.
#[derive(Debug, Subcommand)]
pub enum CacheCommand {
    /// Download build artifacts for the workspace.
    Get(CacheGetArgs),
    /// Upload the artifacts of a mappings file from the Lake cache to an
    /// S3 cache service, as `lake cache put` does.
    ///
    /// The key is in `LAKE_CACHE_KEY` as `ID:SECRET`, and a session token
    /// can be in `LAKE_CACHE_SESSION_TOKEN`. The global `--toolchain` sets
    /// the toolchain of the upload.
    Put(CachePutArgs),
    /// Copy the artifacts of a mappings file to a staging directory, as
    /// `lake cache stage` does.
    Stage(CacheStageArgs),
    /// Copy the artifacts of a staging directory into the Lake cache and
    /// write their outputs files, as `lake cache unstage` does.
    Unstage(CacheUnstageArgs),
    /// Upload the artifacts of a staging directory to an S3 cache service,
    /// as `lake cache put-staged` does.
    ///
    /// The global `--toolchain` sets the toolchain of the upload. There is
    /// none by default.
    PutStaged(CachePutStagedArgs),
    /// Remove all cached data from the store.
    Clean {
        /// Not supported yet: the store does not keep the data of each
        /// package apart.
        #[arg(hide = true)]
        packages: Vec<String>,
    },
    /// Remove the data that no installed toolchain uses.
    Prune {
        /// Also remove the toolchains and the data that zan can download
        /// again.
        #[arg(long)]
        ci: bool,
        /// Show what zan would remove, and do not remove it.
        #[arg(long)]
        dry_run: bool,
    },
    /// Write the path of the store.
    Dir,
    /// Show the disk use of the store and of each bucket.
    Size,
    /// Show hit rates, bytes saved and the slowest downloads.
    Stats,
    /// Hash the Mathlib build trees in the store again, and mark a damaged
    /// tree to build again.
    Verify,
}

/// Arguments of `zan cache stage`.
#[derive(Debug, Clone, Args)]
pub struct CacheStageArgs {
    /// The mappings file, for example from `lake build -o`.
    pub mappings: PathBuf,
    /// The staging directory. zan makes it if it does not exist.
    pub dir: PathBuf,
    /// Copy each artifact again, also if it is in the staging directory.
    #[arg(long)]
    pub force_overwrite: bool,
}

/// Arguments of `zan cache unstage`.
#[derive(Debug, Clone, Args)]
pub struct CacheUnstageArgs {
    /// The staging directory.
    pub dir: PathBuf,
    /// The package of the outputs. The default is the root package.
    pub package: Option<String>,
    /// The cache service that the outputs come from.
    #[arg(long, value_name = "NAME")]
    pub service: Option<String>,
    /// The scope of the outputs on the service. It needs `--service`.
    #[arg(long, value_name = "SCOPE", conflicts_with = "repo")]
    pub scope: Option<String>,
    /// The GitHub repository of the outputs on the service, as
    /// `owner/name`. It needs `--service`.
    #[arg(long, value_name = "REPO")]
    pub repo: Option<String>,
    /// Replace the artifacts and the outputs files that are in the Lake
    /// cache.
    #[arg(long)]
    pub force_overwrite: bool,
}

/// The options that `zan cache put` and `zan cache put-staged` share.
#[derive(Debug, Clone, Args)]
pub struct CacheUploadArgs {
    /// The cache service. zan looks for it only in the Lake system
    /// configuration, as Lake does for uploads.
    #[arg(long, value_name = "NAME")]
    pub service: Option<String>,
    /// Upload under this scope, as it is.
    #[arg(long, value_name = "SCOPE", conflicts_with = "repo")]
    pub scope: Option<String>,
    /// Upload under this GitHub repository, as `owner/name`, with the
    /// platform and the toolchain.
    #[arg(long, value_name = "REPO")]
    pub repo: Option<String>,
    /// The platform of the upload, for example `x86_64-unknown-linux-gnu`.
    #[arg(long, value_name = "TARGET")]
    pub platform: Option<String>,
    /// Replace the artifacts and the mappings file that are on the service.
    #[arg(long)]
    pub force_overwrite: bool,
    /// The most uploads at the same time.
    #[arg(long, value_name = "N", default_value_t = 16)]
    pub max_transfers: usize,
}

/// Arguments of `zan cache put`.
#[derive(Debug, Clone, Args)]
pub struct CachePutArgs {
    /// The mappings file, for example from `lake build -o`.
    pub mappings: PathBuf,
    /// The package of the outputs. The default is the root package.
    #[arg(long, value_name = "NAME")]
    pub package: Option<String>,
    /// Not supported: use `zan cache stage` and `zan cache put-staged` to
    /// upload for another revision.
    #[arg(long, value_name = "REV", hide = true)]
    pub rev: Option<String>,
    /// The options of the upload.
    #[command(flatten)]
    pub upload: CacheUploadArgs,
}

/// Arguments of `zan cache put-staged`.
#[derive(Debug, Clone, Args)]
pub struct CachePutStagedArgs {
    /// The staging directory.
    pub dir: PathBuf,
    /// The Git revision of the outputs.
    #[arg(long, value_name = "REV")]
    pub rev: Option<String>,
    /// The options of the upload.
    #[command(flatten)]
    pub upload: CacheUploadArgs,
}

/// Arguments of `zan cache get`.
#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Clone, Args)]
pub struct CacheGetArgs {
    /// Packages, files or modules. The default is the full workspace.
    pub items: Vec<String>,
    /// The name of the cache service.
    #[arg(long, value_name = "NAME")]
    pub service: Option<String>,
    /// Get the artifacts for this revision.
    #[arg(long, value_name = "REV")]
    pub rev: Option<String>,
    /// Use the Mathlib cache protocol.
    #[arg(long, conflicts_with = "lake")]
    pub mathlib: bool,
    /// Use the Lake cache protocol.
    #[arg(long)]
    pub lake: bool,
    /// Download again, also when the artifacts are in the store.
    #[arg(long)]
    pub force: bool,
    /// Get only the Mathlib modules that the files of the project import,
    /// with their imports. This is for CI: after it, an import of a module
    /// that zan did not get makes `lake build` build that part of Mathlib
    /// from source. Run `zan cache get` to get all.
    #[arg(long, conflicts_with_all = ["items", "lake"])]
    pub needed: bool,
}

/// Arguments of `zan gc`.
#[derive(Debug, Args)]
pub struct GcArgs {
    /// Show what zan would remove, and do not remove it.
    #[arg(long)]
    pub dry_run: bool,
    /// Keep a toolchain that zan used in the last N days, and the projects
    /// in the record of zan that somebody used in this time. The default
    /// is 30.
    #[arg(long, value_name = "N")]
    pub keep_days: Option<u32>,
}

/// Subcommands of `zan tool`.
#[derive(Debug, Subcommand)]
pub enum ToolCommand {
    /// Run a tool for the active toolchain. `zanx TOOL ARGS` does the same.
    ///
    /// zan builds the tool from source the first time, one time for each
    /// toolchain, and keeps it in the cache. The first run needs the
    /// network and can take some minutes. The tool then gets stdin, stdout
    /// and stderr with no change, and its exit code is the exit code of
    /// zan.
    ///
    /// In a project, the tool gets the toolchain of the project and the
    /// environment of `lake env`, so it can import the modules that are
    /// built. zan does not build the project. Outside a project, the tool
    /// gets the default toolchain and can import only Lean itself.
    ///
    /// The tool can also be a repository on GitHub, for example
    /// `leanprover/lean4export`. Its build runs its lakefile, so zan asks
    /// you before the first build of each commit. zan keeps only the
    /// program, so a tool that needs other files of its build can fail.
    Run {
        /// The tool: `repl` (the REPL of leanprover-community), or
        /// OWNER/REPO on GitHub. zan takes the version of the tool with
        /// the name of the toolchain. Use `repl@v4.36.0` for another
        /// version: a tag, or a full commit.
        tool: String,
        /// The executable of the repository. The default is the only one,
        /// or the one with the name of the repository.
        #[arg(long, value_name = "NAME")]
        exe: Option<String>,
        /// Answer yes to the question before the first build. zan keeps
        /// the answer for this commit of this repository, until
        /// `zan cache clean`.
        #[arg(long, short = 'y')]
        yes: bool,
        /// The arguments for the tool.
        #[arg(last = true)]
        args: Vec<OsString>,
    },
    /// Install a tool for the active toolchain.
    Install {
        /// The tool.
        tool: String,
    },
    /// List the installed tools.
    List,
}

/// Subcommands of `zan self`.
#[derive(Debug, Subcommand)]
pub enum SelfCommand {
    /// Update zan.
    Update {
        /// Install this version.
        #[arg(long, value_name = "VERSION")]
        version: Option<String>,
        /// Show what zan would do, and do not do it.
        #[arg(long)]
        dry_run: bool,
    },
    /// Make the proxies next to zan, or take over the names of elan.
    Install {
        /// Also put zan at the names in the `bin` directory of elan, so
        /// that VS Code runs zan. `zan elan restore` undoes it.
        #[arg(long)]
        as_elan: bool,
    },
    /// Remove zan, its proxies and the lines that the installer added to
    /// shell profiles. If a package manager installed zan, zan keeps the
    /// binary and names the command that removes it.
    Uninstall {
        /// Also remove the store, the settings and the data directory of zan.
        #[arg(long)]
        purge: bool,
        /// Do not ask before `--purge` removes files.
        #[arg(long, short = 'y')]
        yes: bool,
    },
}

/// Subcommands of `zan elan`.
#[derive(Debug, Subcommand)]
pub enum ElanCommand {
    /// Undo `zan self install --as-elan`: put each file of elan back.
    Restore,
}

/// Arguments of `zan doctor`.
#[derive(Debug, Args)]
pub struct DoctorArgs {
    /// Do the slow checks too.
    #[arg(long)]
    pub deep: bool,
    /// Check that the network hosts are reachable.
    #[arg(long)]
    pub network: bool,
    /// Write a block with no private data for a bug report.
    #[arg(long)]
    pub report: bool,
}

/// The shells for `zan generate-shell-completion`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Shell {
    /// Bash.
    Bash,
    /// Elvish.
    Elvish,
    /// Fish.
    Fish,
    /// Nushell.
    Nushell,
    /// PowerShell.
    Powershell,
    /// Zsh.
    Zsh,
}

/// Arguments of `zan generate-shell-completion`.
#[derive(Debug, Args)]
pub struct CompletionArgs {
    /// The shell.
    #[arg(value_enum)]
    pub shell: Shell,
}

/// Arguments of `zan help`.
#[derive(Debug, Args)]
pub struct HelpArgs {
    /// A command (for example `cache get`), an error code (for example `Z0201`) or a topic.
    pub topic: Vec<String>,
}

impl Command {
    /// The command path, for example `cache get`.
    pub fn path(&self) -> String {
        let (name, sub) = match self {
            Self::New(_) => ("new", None),
            Self::Init(_) => ("init", None),
            Self::Add(_) => ("add", None),
            Self::Remove(_) => ("remove", None),
            Self::Update(_) => ("update", None),
            Self::Upgrade(_) => ("upgrade", None),
            Self::Sync(_) => ("sync", None),
            Self::Lock(_) => ("lock", None),
            Self::Tree(_) => ("tree", None),
            Self::Workspace(WorkspaceCommand::Add { .. }) => ("workspace", Some("add")),
            Self::Lakefile(LakefileCommand::Translate) => ("lakefile", Some("translate")),
            Self::Why(_) => ("why", None),
            Self::Outdated => ("outdated", None),
            Self::Vendor(_) => ("vendor", None),
            Self::Pack(args) => ("pack", args.command.as_ref().map(|_| "import")),
            Self::Export(ExportCommand::Nix(_)) => ("export", Some("nix")),
            Self::Publish(_) => ("publish", None),
            Self::Build(_) => ("build", None),
            Self::Plan(_) => ("plan", None),
            Self::WhyRebuild(_) => ("why-rebuild", None),
            Self::Watch(_) => ("watch", None),
            Self::Run(_) => ("run", None),
            Self::Test(_) => ("test", None),
            Self::Check(_) => ("check", None),
            Self::Lint(_) => ("lint", None),
            Self::Fmt => ("fmt", None),
            Self::Env(_) => ("env", None),
            Self::Clean(_) => ("clean", None),
            Self::Toolchain(sub) => ("toolchain", Some(sub.name())),
            Self::Cache(sub) => ("cache", Some(sub.name())),
            Self::Gc(_) => ("gc", None),
            Self::Tool(sub) => ("tool", Some(sub.name())),
            Self::Pool(_) => ("pool", None),
            Self::Serve(_) => ("serve", None),
            Self::Zan(sub) => ("self", Some(sub.name())),
            Self::Elan(sub) => ("elan", Some(sub.name())),
            Self::Doctor(_) => ("doctor", None),
            Self::GenerateShellCompletion(_) => ("generate-shell-completion", None),
            Self::Help(_) => ("help", None),
        };
        match sub {
            Some(sub) => format!("{name} {sub}"),
            None => name.to_owned(),
        }
    }
}

impl ToolchainCommand {
    fn name(&self) -> &'static str {
        match self {
            Self::Install { .. } => "install",
            Self::List => "list",
            Self::Uninstall { .. } => "uninstall",
            Self::Pin { .. } => "pin",
            Self::Default { .. } => "default",
            Self::Which { .. } => "which",
            Self::Show => "show",
            Self::ImportElan => "import-elan",
            Self::Keep { .. } => "keep",
        }
    }
}

impl CacheCommand {
    fn name(&self) -> &'static str {
        match self {
            Self::Get(_) => "get",
            Self::Put(_) => "put",
            Self::Stage(_) => "stage",
            Self::Unstage(_) => "unstage",
            Self::PutStaged(_) => "put-staged",
            Self::Clean { .. } => "clean",
            Self::Prune { .. } => "prune",
            Self::Dir => "dir",
            Self::Size => "size",
            Self::Stats => "stats",
            Self::Verify => "verify",
        }
    }
}

impl ToolCommand {
    fn name(&self) -> &'static str {
        match self {
            Self::Run { .. } => "run",
            Self::Install { .. } => "install",
            Self::List => "list",
        }
    }
}

impl ElanCommand {
    fn name(&self) -> &'static str {
        match self {
            Self::Restore => "restore",
        }
    }
}

impl SelfCommand {
    fn name(&self) -> &'static str {
        match self {
            Self::Update { .. } => "update",
            Self::Install { .. } => "install",
            Self::Uninstall { .. } => "uninstall",
        }
    }
}
