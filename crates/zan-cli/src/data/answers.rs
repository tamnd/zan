//! The table of [`super::ANSWERS`].

use super::Kind::{Bool, Choice, Count, List, Object, Text};
use super::{Answer, Field, Kind, answer, field};

/// The commands with no `result` line. Their program or their text has
/// stdout for itself, and `lake check --json` writes one JSON value.
pub const OWN_STDOUT: &[&str] = &[
    "check",
    "generate-shell-completion",
    "help",
    "pool",
    "tool run",
];

/// The commands whose `data` is always `null`.
pub const NO_DATA: &[&str] = &["watch"];

const TEXTS: Kind = List(&Text);

/// The `data` of each command, in the order of the help.
pub const ANSWERS: &[Answer] = &[
    answer("new", PROJECT),
    answer("init", PROJECT),
    answer("toolchain install", TOOLCHAIN_INSTALL),
    answer("toolchain list", TOOLCHAIN_LIST),
    answer("toolchain uninstall", TOOLCHAIN_UNINSTALL),
    answer("toolchain pin", TOOLCHAIN_PIN),
    answer("toolchain pin", TOOLCHAIN_OVERRIDE).with("`--override`"),
    answer("toolchain pin", TOOLCHAIN_UNSET).with("`--override --unset`"),
    answer("toolchain default", TOOLCHAIN_DEFAULT),
    answer("toolchain which", TOOLCHAIN_WHICH),
    answer("toolchain show", TOOLCHAIN_SHOW),
    answer("cache get", CACHE_GET).null("the Mathlib of the project is in a shared directory"),
    answer("cache get", CACHE_GET_LAKE).with("`--lake`"),
    answer("cache clean", CACHE_CLEAN).null(NO_STORE),
    answer("cache prune", PRUNED)
        .more(CACHE_PRUNE)
        .null(NO_STORE),
    answer("cache verify", CACHE_VERIFY).null(NO_STORE),
    answer("cache dir", CACHE_DIR),
    answer("cache size", CACHE_SIZE),
    answer("cache put", CACHE_PUT),
    answer("cache put-staged", CACHE_PUT),
    answer("cache stage", CACHE_STAGE),
    answer("cache unstage", CACHE_UNSTAGE),
    answer("gc", PRUNED).more(GC).null(NO_STORE),
    answer("update", UPDATED).null(LAKE_UPDATES),
    answer("update", UPDATE_DRY_RUN).with("`--dry-run`"),
    answer("upgrade", UPGRADE),
    answer("upgrade", UPGRADE_NOTHING).with("a package that is at this revision already"),
    answer("add", UPDATED),
    answer("remove", UPDATED),
    answer("tree", TREE).beside(TREE_BESIDE),
    answer("why", WHY).beside(WHY_BESIDE),
    answer("outdated", OUTDATED).beside(OUTDATED_BESIDE),
    answer("plan", PLAN),
    answer("build", BUILD),
    answer("run", BUILD)
        .with("a build that failed. If it works, stdout is the output of the program"),
    answer("test", TEST),
    answer("lint", LINT),
    answer("why-rebuild", WHY_REBUILD),
    answer("lock", WRITTEN),
    answer("lock", LOCK_CHECK).with("`--check`"),
    answer("lock", LOCK_NORMALIZE).with("`--normalize`"),
    answer("sync", SYNC),
    answer("sync", SYNC_CHECK).with("`--check`"),
    answer("pack", PACK),
    answer("pack import", PACK_IMPORT),
    answer("vendor", VENDOR),
    answer("export nix", EXPORT_NIX).null("the build in `zan.nix` runs it"),
    answer("self update", SELF_UPDATE),
    answer("self install", SELF_INSTALL),
    answer("self uninstall", SELF_UNINSTALL),
    answer("elan restore", ELAN_RESTORE),
    answer("publish", PUBLISH),
    Answer {
        data: List(&Object(DOCTOR)),
        ..answer("doctor", &[]).beside(DOCTOR_BESIDE)
    },
];

const NO_STORE: &str = "there is no store yet";
const LAKE_UPDATES: &str = "Lake did the update";

const PROJECT: &[Field] = &[
    field("name", Text, "The name of the project."),
    field("path", Text, "The directory of the project."),
    field(
        "template",
        Choice(&["std", "exe", "lib", "math-lax", "math"]),
        "The template.",
    ),
    field("config", Text, "The name of the lakefile."),
    field("toolchain", Text, "The toolchain in `lean-toolchain`."),
    field("installed", Bool, "The toolchain is installed."),
    field(
        "files",
        TEXTS,
        "The files that zan wrote, or `null` if Lake wrote them.",
    )
    .or_null(),
];

const TOOLCHAIN_INSTALL: &[Field] = &[field("paths", TEXTS, "The directories of the toolchains.")];

const TOOLCHAIN_LIST: &[Field] = &[
    field(
        "toolchains",
        List(&Object(TOOLCHAIN)),
        "The installed toolchains.",
    ),
    field(
        "available",
        Object(AVAILABLE),
        "The newest release of each channel. It is empty if zan did not get the list of releases.",
    ),
];

const TOOLCHAIN: &[Field] = &[
    field("name", Text, "The name."),
    field("path", Text, "The directory."),
    field(
        "source",
        Choice(&["zan", "elan"]),
        "The program that installed it.",
    ),
    field("bytes", Count, "The disk use.").when("zan measured it"),
];

const AVAILABLE: &[Field] = &[
    field("stable", Text, "The newest stable release.").when("there is one"),
    field("beta", Text, "The newest release candidate.").when("there is one"),
    field("nightly", Text, "The newest nightly release.").when("there is one"),
];

const TOOLCHAIN_UNINSTALL: &[Field] = &[field("removed", TEXTS, "The toolchains that are gone.")];

const TOOLCHAIN_PIN: &[Field] = &[
    field("name", Text, "The name that zan wrote to `lean-toolchain`."),
    field("resolved", Text, "The release of this name."),
    field("path", Text, "The `lean-toolchain` file."),
    field(
        "old",
        Text,
        "The name before, or `null` if there was no file.",
    )
    .or_null(),
    field("changed", Bool, "The file is new or different."),
];

const TOOLCHAIN_OVERRIDE: &[Field] = &[
    field("path", Text, "The directory with the override."),
    field("name", Text, "The name of the toolchain."),
    field("resolved", Text, "The release of this name."),
];

const TOOLCHAIN_UNSET: &[Field] = &[
    field("path", Text, "The directory."),
    field(
        "old",
        Text,
        "The override that is gone, or `null` if there was none.",
    )
    .or_null(),
];

const TOOLCHAIN_DEFAULT: &[Field] = &[
    field(
        "name",
        Text,
        "The new default, or `null` after `zan toolchain default none`.",
    )
    .or_null(),
    field("resolved", Text, "The release of this name, or `null`.").or_null(),
];

const TOOLCHAIN_WHICH: &[Field] = &[
    field("name", Text, "The active toolchain."),
    field("program", Text, "The name of the program."),
    field("path", Text, "The file of the program."),
];

const TOOLCHAIN_SHOW: &[Field] = &[
    field("name", Text, "The active toolchain."),
    field(
        "channel",
        Text,
        "The channel that gave this release, such as `stable`, or `null`.",
    )
    .or_null(),
    field("reason", Object(REASON), "Why this toolchain is active."),
    field("installed", Bool, "The toolchain is installed."),
    field(
        "path",
        Text,
        "Its directory, or `null` if it is not installed.",
    )
    .or_null(),
    field(
        "source",
        Choice(&["zan", "elan"]),
        "The program that installed it, or `null`.",
    )
    .or_null(),
];

const REASON: &[Field] = &[
    field(
        "kind",
        Choice(&[
            "argument",
            "environment",
            "override",
            "toolchain-file",
            "leanpkg-file",
            "in-toolchain-dir",
            "default",
        ]),
        "What names the toolchain.",
    ),
    field("path", Text, "The file or directory, or `null`.").or_null(),
];

const CACHE_GET: &[Field] = &[
    field("backend", Text, "The cache. It is `mathlib`."),
    field(
        "needed",
        Bool,
        "zan got only the modules that the project needs.",
    ),
    field(
        "leantar",
        Choice(&["fork", "toolchain"]),
        "The `leantar` that unpacked the files: the one of zan, or the one of the toolchain.",
    ),
    field(
        "leantar_failures",
        Count,
        "How often the `leantar` of the toolchain took over.",
    ),
    field(
        "closure",
        Text,
        "A hash of the modules. It is the same for the same files.",
    )
    .when("`needed` is true"),
    field("modules", Count, "The modules."),
    field("cached", Count, "The files that were in the store before."),
    field("downloaded", Count, "The files that zan downloaded."),
    field("bytes", Count, "The size of the downloads."),
    field("missing", Count, "The files that the cache does not have."),
    field("unpacked", Count, "The files that zan unpacked."),
    field(
        "up_to_date",
        Count,
        "The modules that were in place before.",
    ),
    field(
        "linked",
        Count,
        "The modules that zan linked from the store.",
    ),
];

const CACHE_GET_LAKE: &[Field] = &[field(
    "packages",
    List(&Object(CACHE_GET_PACKAGE)),
    "The packages.",
)];

const CACHE_GET_PACKAGE: &[Field] = &[
    field("name", Text, "The name."),
    field("rev", Text, "The commit."),
    field("artifacts", Count, "The files of the build."),
    field("present", Count, "The files that were there before."),
    field("downloaded", Count, "The files that zan downloaded."),
    field("bytes", Count, "The size of the downloads."),
];

const CACHE_CLEAN: &[Field] = &[
    field("path", Text, "The directory of the store."),
    field("entries", Count, "The files and directories that are gone."),
    field("bytes", Count, "Their size."),
    field(
        "busy",
        TEXTS,
        "The paths that stay, because another process uses them.",
    ),
];

/// The fields that `zan cache prune` and `zan gc` share.
const PRUNED: &[Field] = &[
    field("objects", Count, "The files of the store that are gone."),
    field("tmp", Count, "The old temporary files that are gone."),
    field(
        "compiled",
        Count,
        "The compiled files that are gone, because no build used them for a long time.",
    ),
    field(
        "buckets",
        TEXTS,
        "The parts of an older store that are gone.",
    ),
    field("bytes", Count, "The size of all that is gone."),
    field(
        "linked",
        Count,
        "The files that stay, because a project shares them.",
    ),
    field("young", Count, "The files that stay, because they are new."),
    field("young_bytes", Count, "Their size."),
    field(
        "young_until_ms",
        Count,
        "The time when the last of them is old, in milliseconds since 1970, or `null`.",
    )
    .or_null(),
    field(
        "busy",
        Count,
        "The temporary files that stay, because a process uses them.",
    ),
];

const CACHE_PRUNE: &[Field] = &[
    field("trees", Count, "The file lists of the store that are gone."),
    field(
        "dry_run",
        Bool,
        "zan removed nothing, because of `--dry-run`.",
    ),
    field(
        "toolchains",
        Count,
        "The toolchains that are gone, because of `--ci`.",
    ),
    field(
        "entries",
        Count,
        "The downloads that are gone, because of `--ci`.",
    ),
    field("entry_bytes", Count, "Their size."),
];

const CACHE_VERIFY: &[Field] = &[
    field("trees", Count, "The Mathlib builds that zan checked."),
    field("modules", Count, "Their modules."),
    field("damaged", Count, "The builds with a changed file."),
];

const CACHE_DIR: &[Field] = &[field("path", Text, "The directory of the store.")];

const CACHE_SIZE: &[Field] = &[
    field("path", Text, "The directory of the store."),
    field("exists", Bool, "The store is there."),
    field("bytes", Count, "The disk use of the store."),
    field("shared", Count, "The part that projects share."),
    field("buckets", List(&Object(BUCKET)), "The parts of the store."),
    field(
        "projects",
        List(&Object(PROJECT_SIZE)),
        "The projects that used zan.",
    ),
];

const BUCKET: &[Field] = &[
    field("name", Text, "The name of the directory."),
    field("bytes", Count, "The disk use."),
    field("shared", Count, "The part that projects share."),
    field("files", Count, "The files."),
    field("dirs", Count, "The entries that are directories."),
];

const PROJECT_SIZE: &[Field] = &[
    field("path", Text, "The directory of the project."),
    field("exists", Bool, "The directory is there."),
    field("toolchain", Text, "The toolchain of the last use."),
    field("own_bytes", Count, "The disk use of the project alone."),
    field(
        "shared_bytes",
        Count,
        "The part that it shares with the store.",
    ),
    field(
        "archives",
        Count,
        "The Mathlib files in the store for this project.",
    ),
    field("archive_bytes", Count, "Their size."),
];

const CACHE_PUT: &[Field] = &[
    field("rev", Text, "The commit."),
    field("artifacts", Count, "The files of the build."),
    field("uploaded", Count, "The files that zan uploaded."),
    field("present", Count, "The files that the cache had before."),
    field("bytes", Count, "The size of the uploads."),
    field(
        "mappings",
        Choice(&["uploaded", "replaced", "same", "different", "not-compared"]),
        "What zan did with the list of the files. `different` means that the cache has another list, and zan did not replace it.",
    ),
];

const CACHE_STAGE: &[Field] = &[
    field("dir", Text, "The directory with the copies."),
    field("artifacts", Count, "The files of the build."),
    field("copied", Count, "The files that zan copied."),
    field("kept", Count, "The files that were there before."),
    field("bytes", Count, "The size of the copied files."),
];

const CACHE_UNSTAGE: &[Field] = &[
    field("package", Text, "The name of the package."),
    field("artifacts", Count, "The files of the build."),
    field("placed", Count, "The files that zan copied to the cache."),
    field("kept", Count, "The files that were in the cache before."),
    field("bytes", Count, "The size of the copied files."),
    field("outputs", Count, "The records of builds that zan wrote."),
    field(
        "outputs_kept",
        Count,
        "The records of builds that were there before.",
    ),
];

const GC: &[Field] = &[
    field(
        "object_trees",
        Count,
        "The file lists of the store that are gone.",
    ),
    field("toolchains", Count, "The toolchains that are gone."),
    field("toolchain_bytes", Count, "Their size.").when("`--dry-run`"),
    field("archives", Count, "The Mathlib files that are gone."),
    field("archive_bytes", Count, "Their size."),
    field(
        "archives_kept_unknown",
        Count,
        "The Mathlib files that stay, because zan does not know who uses them.",
    ),
    field("archives_kept_unknown_bytes", Count, "Their size."),
    field(
        "archives_busy",
        Bool,
        "All Mathlib files stay, because a download runs.",
    ),
    field("trees", Count, "The Mathlib builds that are gone."),
    field("tree_bytes", Count, "Their size."),
    field(
        "trees_kept_unused",
        Count,
        "The Mathlib builds that no project uses, but that are not old.",
    ),
    field("trees_kept_unused_bytes", Count, "Their size."),
    field(
        "trees_busy",
        Count,
        "The Mathlib builds that stay, because a process uses them.",
    ),
    field("packs", Count, "The Git downloads that are gone."),
    field("pack_bytes", Count, "Their size."),
    field("package_trees", Count, "The package sources that are gone."),
    field("package_tree_bytes", Count, "Their size."),
    field("hash_lists", Count, "The lists of hashes that are gone."),
    field("hash_list_bytes", Count, "Their size."),
    field(
        "toolchain_files",
        Count,
        "The records of old toolchains that are gone.",
    ),
    field("toolchain_file_bytes", Count, "Their size."),
    field("tools", Count, "The built tools that are gone."),
    field("tool_bytes", Count, "Their size."),
    field(
        "tools_kept_unused",
        Count,
        "The tools that no project uses, but that are not old.",
    ),
    field("tools_kept_unused_bytes", Count, "Their size."),
    field(
        "tools_busy",
        Count,
        "The tools that stay, because a process uses them.",
    ),
    field(
        "lake_bytes",
        Count,
        "The size of the artifact cache of Lake. zan removes nothing there.",
    ),
    field("lake_old_bytes", Count, "The part of it that is old."),
    field("projects", Count, "The projects that used zan."),
    field(
        "projects_missing",
        Count,
        "The projects whose directory is gone.",
    ),
];

const WRITTEN: &[Field] = &[field("written", TEXTS, "The files that zan wrote.")];

const UPDATED: &[Field] = &[
    field("written", TEXTS, "The files that zan wrote."),
    field(
        "changed",
        Count,
        "The number of packages that zan checked out or changed, or `null` if this failed.",
    )
    .or_null(),
];

const UPDATE_DRY_RUN: &[Field] = &[
    field("would_write", TEXTS, "The files that zan would write."),
    field("would_change", Count, "The packages that would change."),
];

const UPGRADE: &[Field] = &[
    field("package", Text, "The package that you upgrade."),
    field("rev", Text, "Its new revision."),
    field(
        "toolchain",
        Object(OLD_AND_NEW),
        "The toolchain before and after.",
    ),
    field(
        "requires",
        List(&Object(NEW_REQUIRE)),
        "The changed `require`s of the lakefile.",
    ),
    field("packages", List(&Object(NEW_PIN)), "The changed packages."),
    field(
        "build",
        Choice(&["not-run", "skipped", "ok", "failed"]),
        "The build that tests the upgrade.",
    ),
    field("applied", Bool, "The project has the new versions."),
];

const OLD_AND_NEW: &[Field] = &[
    field("old", Text, "The toolchain before."),
    field("new", Text, "The toolchain after."),
];

const NEW_REQUIRE: &[Field] = &[
    field("name", Text, "The package."),
    field(
        "old",
        Text,
        "The revision before, or `null` if there was none.",
    )
    .or_null(),
    field("new", Text, "The new revision."),
];

const NEW_PIN: &[Field] = &[
    field("name", Text, "The name."),
    field(
        "old",
        Text,
        "The commit or the directory before, or `null` if the package is new.",
    )
    .or_null(),
    field(
        "new",
        Text,
        "The commit or the directory after, or `null` if the package is gone.",
    )
    .or_null(),
    field("why", Text, "Why it changed."),
];

const UPGRADE_NOTHING: &[Field] = &[
    field("package", Text, "The package."),
    field("rev", Text, "The revision that it asks for."),
    field(
        "applied",
        Bool,
        "It is `false`: there was nothing to change.",
    ),
];

const TREE_BESIDE: &[Field] = &[field("summary", Object(TREE_SUMMARY), "The counts.")];

const TREE_SUMMARY: &[Field] = &[
    field("packages", Count, "The packages in the manifest."),
    field("missing", Count, "The packages that are not on the disk."),
];

const TREE: &[Field] = &[
    field("root", Object(TREE_ROOT), "The project."),
    field("packages", List(&Object(TREE_PACKAGE)), "The packages."),
    field(
        "not_reached",
        TEXTS,
        "The packages in the manifest that no `require` leads to.",
    ),
];

const TREE_ROOT: &[Field] = &[
    field("name", Text, "The name."),
    field("toolchain", Text, "The `lean-toolchain`, or `null`.").or_null(),
    field(
        "requires",
        List(&Object(REQUIRE)),
        "The `require`s, or `null` if zan did not read them.",
    )
    .or_null(),
    field("not_read", Text, NOT_READ).or_null(),
];

const NOT_READ: &str = "Why zan did not read all `require`s, or `null`.";

const TREE_PACKAGE: &[Field] = &[
    field("name", Text, "The name."),
    field(
        "rev",
        Text,
        "The commit. For a path package, the directory.",
    ),
    field(
        "input_rev",
        Text,
        "The revision in the `require`, or `null`.",
    )
    .or_null(),
    field(
        "inherited",
        Bool,
        "Another package requires it, not the project.",
    ),
    field("toolchain", Text, "The `lean-toolchain`, or `null`.").or_null(),
    field("missing", Bool, "The package is not on the disk."),
    field(
        "requires",
        List(&Object(REQUIRE)),
        "The `require`s, or `null` if zan did not read them.",
    )
    .or_null(),
    field("not_read", Text, NOT_READ).or_null(),
];

const REQUIRE: &[Field] = &[
    field("name", Text, "The package that it requires."),
    field("file", Text, "The lakefile."),
    field("line", Count, "The line, or `null`.").or_null(),
    field("rev", Text, "The revision, or `null`.").or_null(),
];

const WHY_BESIDE: &[Field] = &[field("summary", Object(WHY_SUMMARY), "The counts.")];

const WHY_SUMMARY: &[Field] = &[field(
    "chains",
    Count,
    "The ways from the project to the package.",
)];

const WHY: &[Field] = &[
    field("package", Text, "The package."),
    field("root", Bool, "The package is the project itself."),
    field(
        "rev",
        Text,
        "The commit. For a path package, the directory. `null` for the project.",
    )
    .or_null(),
    field(
        "input_rev",
        Text,
        "The revision in the `require`, or `null`.",
    )
    .or_null(),
    field(
        "pinned_by",
        Object(PINNED_BY),
        "What decided the revision, or `null` if zan does not know it.",
    )
    .or_null(),
    field(
        "chains",
        List(&Object(CHAIN)),
        "The ways from the project to the package.",
    ),
    field("chains_total", Count, "The number of all ways."),
    field("chains_cut", Bool, "There are more ways than zan counted."),
    field(
        "not_read",
        List(&Object(UNREAD)),
        "The packages whose `require`s zan did not read.",
    ),
];

const PINNED_BY: &[Field] = &[
    field(
        "kind",
        Choice(&["manifest", "require"]),
        "The manifest of a package, or a `require`.",
    ),
    field("package", Text, "The package with this file."),
    field("file", Text, "The file."),
    field("line", Count, "The line, or `null`.")
        .or_null()
        .when("`kind` is `require`"),
];

const CHAIN: &[Field] = &[
    field(
        "steps",
        List(&Object(STEP)),
        "The `require`s, from the project on.",
    ),
    field(
        "used",
        Bool,
        "This way decided the revision, or `null` if zan does not know it.",
    )
    .or_null(),
];

const STEP: &[Field] = &[
    field("package", Text, "The package with the `require`."),
    field("file", Text, "Its lakefile."),
    field("line", Count, "The line, or `null`.").or_null(),
    field("rev", Text, "The revision in the `require`, or `null`.").or_null(),
];

const UNREAD: &[Field] = &[
    field("package", Text, "The name."),
    field("why", Text, "The reason."),
];

const OUTDATED_BESIDE: &[Field] = &[field("summary", Object(OUTDATED_SUMMARY), "The counts.")];

const OUTDATED_SUMMARY: &[Field] = &[
    field("packages", Count, "The packages in the manifest."),
    field("checked", Count, "The Git packages that zan checked."),
    field("failed", Count, "The Git packages with an error."),
    field("pack_bytes", Count, "The size of the Git downloads."),
];

const OUTDATED: &[Field] = &[
    field("toolchain", Text, "The toolchain of the project."),
    field("packages", List(&Object(OUTDATED_PACKAGE)), "The packages."),
];

const GIT: &str = "`kind` is `git`";

const OUTDATED_PACKAGE: &[Field] = &[
    field("name", Text, "The name."),
    field(
        "kind",
        Choice(&["git", "path"]),
        "A Git package or a directory.",
    ),
    field(
        "inherited",
        Bool,
        "Another package requires it, not the project.",
    ),
    field("url", Text, "The Git repository.").when(GIT),
    field(
        "parent",
        Text,
        "The package that decides the revision, or `null`.",
    )
    .or_null()
    .when(GIT),
    field("current", Object(CURRENT), "The version now.").when(GIT),
    field(
        "compatible",
        Object(COMPATIBLE),
        "The newest version for the toolchain of the project, or `null`.",
    )
    .or_null()
    .when(GIT),
    field("latest", Object(LATEST), "The newest version, or `null`.")
        .or_null()
        .when(GIT),
    field("error", Object(ERROR), "Why there is no answer, or `null`.")
        .or_null()
        .when(GIT),
];

const CURRENT: &[Field] = &[
    field("rev", Text, "The tag of the commit, or `null`.").or_null(),
    field("commit", Text, "The commit."),
    field(
        "input_rev",
        Text,
        "The revision in the `require`, or `null`.",
    )
    .or_null(),
];

const NEXT_TOOLCHAIN: &str = "Its `lean-toolchain`, or `null` if zan does not know it.";

const COMPATIBLE: &[Field] = &[
    field("rev", Text, "The tag, the branch or the commit."),
    field("commit", Text, "The commit."),
    field("tag", Bool, "`rev` is a tag."),
    field(
        "rule",
        Choice(&[
            "release-tag",
            "reservoir",
            "other-tag",
            "branch-tip",
            "same-minor",
            "older",
            "unchecked",
        ]),
        "How zan found this version. `unchecked` means that zan did not see its toolchain.",
    ),
    field("toolchain", Text, NEXT_TOOLCHAIN).or_null(),
];

const LATEST: &[Field] = &[
    field("rev", Text, "The tag or the branch."),
    field("commit", Text, "The commit."),
    field("tag", Bool, "`rev` is a tag."),
    field("toolchain", Text, NEXT_TOOLCHAIN).or_null(),
];

const ERROR: &[Field] = &[
    field("code", Text, "The error code."),
    field("message", Text, "The message."),
];

const PLAN: &[Field] = &[
    field("tag", Text, "The Lean version."),
    field("githash", Text, "The commit of Lean."),
    field("exact", Bool, "zan knows for each module what Lake does."),
    field("why_not_exact", Text, "Why `exact` is false, or `null`.").or_null(),
    field("counts", Object(PLAN_COUNTS), "The length of each list."),
    field("builds", MODULES, "The modules that Lake builds."),
    field("restores", MODULES, "The modules that Lake restores."),
    field(
        "may_build",
        MODULES,
        "The modules that Lake builds only if the build of an import changes.",
    ),
    field(
        "mismatch",
        MODULES,
        "The modules with a custom target whose hash is not the saved one.",
    ),
    field(
        "unknown",
        MODULES,
        "The modules that zan has no answer for.",
    ),
    field("up_to_date", TEXTS, "The modules that need no work."),
    field("objects", List(&Object(PLAN_FILE)), "The object files."),
    field(
        "links",
        List(&Object(PLAN_FILE)),
        "The static libraries and the executables.",
    ),
    field(
        "not_planned",
        TEXTS,
        "The parts of the build that zan does not plan.",
    ),
];

const MODULES: Kind = List(&Object(PLAN_MODULE));

const PLAN_COUNTS: &[Field] = &[
    field("builds", Count, "The modules in `builds`."),
    field("restores", Count, "The modules in `restores`."),
    field("may_build", Count, "The modules in `may_build`."),
    field("mismatch", Count, "The modules in `mismatch`."),
    field("unknown", Count, "The modules in `unknown`."),
    field("up_to_date", Count, "The modules in `up_to_date`."),
    field("objects", Count, "The files in `objects`."),
    field("links", Count, "The files in `links`."),
];

const PLAN_MODULE: &[Field] = &[
    field("module", Text, "The module."),
    field("package", Text, "Its package, or `null`.").or_null(),
    field("reason", Text, "The reason."),
    field("kind", Choice(UNKNOWN), "The kind of the reason.").when("it is in `unknown`"),
    field(
        "job",
        Choice(&["replayed", "reused", "unpacked"]),
        "The word that Lake prints for this job.",
    )
    .when("it is in `restores`"),
];

const UNKNOWN: &[&str] = &[
    "untested-lake",
    "custom-target",
    "native-libs",
    "postpone-compile",
    "platform-target",
    "not-utf8",
    "imports-itself",
    "missing-artifact",
    "import",
    "ambiguous",
    "missing-source",
    "header",
    "cycle",
    "trace",
    "config",
    "artifact",
    "cache-service",
    "checkout",
    "hidden",
];

const PLAN_FILE: &[Field] = &[
    field("target", Text, "The target of Lake."),
    field("package", Text, "The package."),
    field("file", Text, "The path."),
    field(
        "action",
        Choice(&["up-to-date", "restores", "builds", "may-build", "unknown"]),
        "What Lake does.",
    ),
    field("reason", Text, "The reason, or `null`.").or_null(),
];

const BUILD: &[Field] = &[
    field("builder", Choice(&["zan", "lake"]), "Who did the build."),
    field(
        "built",
        Count,
        "The modules that zan built, or `null` if Lake did the build.",
    )
    .or_null(),
    field(
        "up_to_date",
        Count,
        "The modules that needed no work, or `null` if Lake did the build.",
    )
    .or_null(),
    field(
        "failed",
        Count,
        "The modules with an error, or `null` if Lake did the build.",
    )
    .or_null(),
];

const TEST: &[Field] = &[field(
    "drivers",
    List(&Object(DRIVER)),
    "The test drivers that ran.",
)];

const DRIVER: &[Field] = &[
    field(
        "name",
        Text,
        "The driver, or `null` for the one that Lake runs.",
    )
    .or_null(),
    field("ok", Bool, "The tests passed."),
];

const LINT: &[Field] = &[field(
    "lake",
    TEXTS,
    "The arguments of the `lake` that zan ran.",
)];

const WHY_REBUILD: &[Field] = &[
    field("module", Text, "The module, or `null`.").or_null(),
    field(
        "verdict",
        Choice(&[
            "up-to-date",
            "rebuilds",
            "may-rebuild",
            "restores",
            "unknown",
        ]),
        "The answer.",
    ),
    field(
        "chain",
        List(&Object(LINK)),
        "The imports from the module to the one that changed.",
    ),
    field(
        "cause",
        Object(CAUSE),
        "What changed, or `null` if the module is up to date.",
    )
    .or_null(),
];

const LINK: &[Field] = &[
    field("module", Text, "The module."),
    field(
        "action",
        Choice(&[
            "up-to-date",
            "builds",
            "restores",
            "may-build",
            "mismatch",
            "unknown",
        ]),
        "What Lake does with it.",
    ),
];

const CAUSE: &[Field] = &[
    field(
        "kind",
        Choice(&[
            "toolchain",
            "source",
            "option",
            "setting",
            "imports",
            "import-artifacts",
            "extra-dep",
            "libs",
            "platform",
            "inputs",
            "dep-hash",
            "no-trace",
            "artifact",
            "build",
            "restore",
            "download",
            "mismatch",
            "unknown",
        ]),
        "The kind of change.",
    ),
    field(
        "input",
        Text,
        "The part that changed, such as a file or the name of an option.",
    ),
    field("recorded", Text, "The value of the last build, or `null`.").or_null(),
    field("current", Text, "The value now, or `null`.").or_null(),
    field("text", Text, "The answer as a sentence."),
    field(
        "unknown_kind",
        Choice(UNKNOWN),
        "Why zan does not know, or `null`. The words are those of `zan plan`.",
    )
    .or_null(),
];

const LOCK_CHECK: &[Field] = &[
    field(
        "differences",
        Count,
        "The differences between the lakefile and the manifest.",
    ),
    field(
        "not_checked",
        TEXTS,
        "The packages that zan could not check, with the reason.",
    ),
    field("ignored", TEXTS, "The files that the check does not read."),
];

const LOCK_NORMALIZE: &[Field] = &[
    field("file", Text, "The manifest."),
    field("changed", Bool, "zan wrote the file again."),
];

const SYNC: &[Field] = &[
    field("packages", Count, "The Git packages in the manifest."),
    field("checked_out", Count, "The packages that zan checked out."),
    field(
        "kept",
        TEXTS,
        "The packages that stay as they are, because they have changes of yours.",
    ),
    field("written", TEXTS, "The files that zan wrote."),
    field("mathlib_cache", Bool, "zan got the build files of Mathlib."),
];

const SYNC_CHECK: &[Field] = &[
    field("missing", TEXTS, "What is missing or wrong, as messages."),
    field("toolchain", Bool, "The toolchain is installed."),
    field("commits", Count, "The Git packages in the manifest."),
    field(
        "archives",
        Count,
        "The Mathlib files that zan looked for, or `null` if it did not look.",
    )
    .or_null(),
    field(
        "not_checked",
        TEXTS,
        "The packages whose build zan did not check.",
    ),
    field(
        "hashes",
        Object(HASHES),
        "The result of `--hashes`, or `null`.",
    )
    .or_null(),
];

const HASHES: &[Field] = &[
    field("clones", Count, "The packages whose source zan compared."),
    field("modules", Count, "The modules whose build zan compared."),
    field(
        "modules_not_checked",
        Count,
        "The modules with no saved hashes.",
    ),
    field(
        "packages",
        List(&Object(HASHED)),
        "The packages with a difference.",
    ),
];

const HASHED: &[Field] = &[
    field("name", Text, "The name."),
    field("changed", TEXTS, "The changed source files.").when("zan compared the source"),
    field("untracked", TEXTS, "The files that are not in Git.").when("zan compared the source"),
    field(
        "filters",
        TEXTS,
        "The files that zan did not compare, because Git changes them at checkout.",
    )
    .when("zan compared the source"),
    field(
        "build_files",
        List(&Object(BAD_FILE)),
        "The changed build files.",
    )
    .when("zan compared the build"),
];

const BAD_FILE: &[Field] = &[
    field("module", Text, "The module."),
    field("path", Text, "The file."),
    field("why", Text, "What is wrong with it."),
];

const PACK: &[Field] = &[
    field("file", Text, "The bundle."),
    field("bytes", Count, "Its size."),
    field("id", Text, "Its id. The same content gives the same id."),
    field("toolchain", Text, "The toolchain in it."),
    field("platforms", TEXTS, "The platforms that it works on."),
    field(
        "not_in_bundle",
        TEXTS,
        "The packages whose build is not in it.",
    ),
    field(
        "mathlib_check_ms",
        Count,
        "The time to check the Mathlib files, or `null` if there are none.",
    )
    .or_null(),
];

const PACK_IMPORT: &[Field] = &[
    field("file", Text, "The bundle."),
    field("id", Text, "Its id."),
    field("toolchain", Text, "The toolchain in it."),
    field("git_new", Count, "The commits that are new in the store."),
    field(
        "git_present",
        Count,
        "The commits that the store had before.",
    ),
    field(
        "mathlib_new",
        Count,
        "The Mathlib files that are new in the store.",
    ),
    field(
        "mathlib_present",
        Count,
        "The Mathlib files that the store had before.",
    ),
    field(
        "mathlib_kept",
        Count,
        "The Mathlib files that the store has with other content. zan kept its own.",
    ),
];

const VENDOR: &[Field] = &[
    field("dir", Text, "The directory of the copies."),
    field("packages", Count, "The Git packages in the manifest."),
    field("copied", Count, "The new copies."),
    field("removed", Count, "The old copies that are gone."),
];

const EXPORT_NIX: &[Field] = &[
    field("file", Text, "The Nix file."),
    field("toolchain", Text, "The toolchain in it."),
    field("packages", Count, "The packages in it."),
    field("mathlib_files", Count, "The Mathlib files in it."),
    field("current", Bool, "The file was up to date before."),
];

const SELF_UPDATE: &[Field] = &[
    field("from", Text, "The version before."),
    field("to", Text, "The version after."),
    field("binary", Text, "The file of zan."),
    field(
        "relinked",
        Count,
        "The names, such as `lean` and `lake`, that now start the new zan.",
    ),
    field("asset", Text, "The archive that zan downloads."),
    field("sha256", Text, "The SHA-256 of the archive."),
    field(
        "dry_run",
        Bool,
        "zan changed nothing, because of `--dry-run`.",
    ),
    field("changed", Bool, "zan is another version now."),
];

const SELF_INSTALL: &[Field] = &[
    field("dir", Text, "The directory of the names."),
    field(
        "manager",
        Text,
        "The package manager that installed zan, or `null`.",
    )
    .or_null(),
    field("made", TEXTS, "The new names, such as `lean` and `lake`."),
    field("relinked", TEXTS, "The names that started another zan."),
    field("unchanged", TEXTS, "The names that were right before."),
    field(
        "kept",
        TEXTS,
        "The names that zan did not touch, because they are not from zan.",
    ),
    field("elan", Text, "The directory of elan, or `null`.").or_null(),
    field("changed", Bool, "A name is new or different."),
    field(
        "taken_over",
        List(&Object(TAKEN)),
        "The directories of elan whose names start zan now, because of `--as-elan`.",
    ),
];

const TAKEN: &[Field] = &[
    field("dir", Text, "The directory."),
    field("replaced", TEXTS, "The programs of elan that zan put away."),
    field("linked", TEXTS, "The new names."),
    field("unchanged", TEXTS, "The names that started zan before."),
];

const SELF_UNINSTALL: &[Field] = &[
    field("version", Text, "The version that is gone."),
    field(
        "manager",
        Text,
        "The package manager that installed zan, or `null`.",
    )
    .or_null(),
    field("binary_removed", Bool, "zan removed its own program."),
    field("files", Count, "The files that are gone."),
    field(
        "path_edits",
        Count,
        "The shell files where zan took its line out.",
    ),
    field(
        "elan_restored",
        TEXTS,
        "The directories where elan has its names again.",
    ),
    field(
        "purged",
        TEXTS,
        "The directories that are gone, because of `--purge`.",
    ),
    field("bytes", Count, "The size of all that is gone."),
    field("next", Text, "What you have to do now, or `null`.").or_null(),
];

const ELAN_RESTORE: &[Field] = &[
    field("changed", Bool, "zan gave a name back."),
    field("dirs", List(&Object(RESTORED)), "The directories of elan."),
];

const RESTORED: &[Field] = &[
    field("dir", Text, "The directory."),
    field("restored", TEXTS, "The programs of elan that are back."),
    field("removed", TEXTS, "The names of zan that are gone."),
    field(
        "kept",
        TEXTS,
        "The names that another program changed, so zan did not touch them.",
    ),
    field("lost", TEXTS, "The programs of elan that zan did not find."),
];

const PUBLISH: &[Field] = &[
    field("package", Text, "The name of the package."),
    field("version", Text, "Its version."),
    field("tag", Text, "The Git tag."),
    field("commit", Text, "The commit of the tag."),
    field("remote", Text, "The Git remote."),
    field(
        "dry_run",
        Bool,
        "zan published nothing, because of `--dry-run`.",
    ),
    field("pushed", Bool, "The tag is on the remote."),
];

const DOCTOR_BESIDE: &[Field] = &[
    field("summary", Object(DOCTOR_SUMMARY), "The counts."),
    field(
        "report",
        Text,
        "The report as Markdown, to paste into an issue.",
    )
    .when("`--report`"),
];

const DOCTOR_SUMMARY: &[Field] = &[
    field("problems", Count, "The checks with `fail`."),
    field("warnings", Count, "The checks with `warn`."),
    field("network", Bool, "zan made the network checks."),
];

const DOCTOR: &[Field] = &[
    field(
        "area",
        Choice(&[
            "install",
            "path",
            "elan",
            "toolchains",
            "store",
            "link-mode",
            "project",
            "system",
            "network",
            "windows",
            "editor",
            "completions",
        ]),
        "What the check is about.",
    ),
    field("check", Text, "The name of the check."),
    field("status", Choice(&["ok", "warn", "fail"]), "The result."),
    field("detail", Text, "What zan found."),
    field("fix", Text, "What you can do, or `null`.").or_null(),
    field("code", Text, "The error code, or `null`.").or_null(),
    field(
        "long_paths_enabled",
        Bool,
        "Windows allows long paths, or `null` if zan did not find the setting.",
    )
    .or_null()
    .when("the check is about long paths on Windows"),
];
