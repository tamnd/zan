//! `zan cache stage` and `zan cache unstage`: move build outputs between
//! the Lake cache and a staging directory, as `lake cache stage` and
//! `lake cache unstage` do. Neither command uses the network.

use std::path::Path;

use zan_cache_lake::config::{LakeEnv, PackageCache, Services};
use zan_cache_lake::{
    CacheMap, LakeCache, LakeCacheProfile, OutputsOrigin, Scope, Service, StagingDir, Unstager,
};
use zan_cli::args::{CacheStageArgs, CacheUnstageArgs, GlobalArgs};
use zan_errors::{Code, Diagnostic};
use zan_imports::Name;
use zan_manifest::{DEFAULT_CONFIG_FILE, Manifest};
use zan_output::{Event, format};
use zan_store::Store;
use zan_toolchain::{Request, Settings};
use zan_version::{LeanRelease, ToolchainName};

use crate::Output;
use crate::cache::{lake_cache_dir, read_packages};
use crate::toolchain::Context;

/// `zan cache stage <mappings> <dir>`.
pub(crate) fn stage(
    args: &CacheStageArgs,
    global: &GlobalArgs,
    out: &Output,
) -> Result<(), Diagnostic> {
    let cx = Context::new(global)?;
    let cache = LakeCache::new(lake_cache_dir(&cx)?);
    let profile = LakeCacheProfile::default();
    let mappings = cx.cwd.join(&args.mappings);
    let text = zan_cache_lake::read_mappings(&mappings).map_err(|e| e.to_diagnostic())?;
    let source = args.mappings.display().to_string();
    let loaded =
        CacheMap::parse(&source, &text, profile.cache_map_schema).map_err(|e| e.to_diagnostic())?;
    for warning in &loaded.warnings {
        out.warn(warning);
    }
    let dir = cx.cwd.join(&args.dir);
    let done = zan_cache_lake::stage(
        &cache,
        &text,
        &loaded.map,
        &source,
        &dir,
        args.force_overwrite,
    )
    .map_err(|e| e.to_diagnostic())?;
    out.event(
        &Event::new("cache_stage", out.elapsed_ms())
            .field("dir", args.dir.display().to_string())
            .field("artifacts", done.artifacts)
            .field("copied", done.copied)
            .field("kept", done.kept)
            .field("bytes", done.bytes),
    );
    out.summary(&format!(
        "staged {} ({}) in `{}`, {} there before",
        format::count(done.copied as u64, "artifact", "artifacts"),
        format::bytes(done.bytes),
        args.dir.display(),
        done.kept
    ));
    Ok(())
}

/// `zan cache unstage <dir> [package]`.
pub(crate) fn unstage(
    args: &CacheUnstageArgs,
    global: &GlobalArgs,
    out: &Output,
) -> Result<(), Diagnostic> {
    let cx = Context::new(global)?;
    let manifest = read_manifest(&cx.cwd)?;
    let package = match args.package.as_deref() {
        Some(spec) if !spec.is_empty() => find_package(&manifest, spec)?,
        _ => root_name(&manifest)?,
    };
    let scope = scope_arg(args)?;
    if scope.is_some() && args.service.is_none() {
        return Err(Diagnostic::new(
            Code::SettingInvalid,
            "`--scope` and `--repo` require `--service`",
        ));
    }
    let since_v4_37 = writes_unset_scope(&cx, global);
    if let Some(name) = &args.service {
        let service = find_service(&cx.cwd, name)?;
        if since_v4_37 {
            check_scope(&service, scope.as_ref())?;
        }
    }
    // Lake v4.37 and later write `"scope": false` when there is no scope.
    // Lake v4.36 writes no `scope` key then.
    let scope = scope.or_else(|| since_v4_37.then_some(Scope::None));

    let profile = LakeCacheProfile::default();
    let staging = StagingDir::open(cx.cwd.join(&args.dir)).map_err(|e| e.to_diagnostic())?;
    let text = staging.read_outputs().map_err(|e| e.to_diagnostic())?;
    let source = staging.outputs_path().display().to_string();
    let loaded =
        CacheMap::parse(&source, &text, profile.cache_map_schema).map_err(|e| e.to_diagnostic())?;
    for warning in &loaded.warnings {
        out.warn(warning);
    }
    let store = Store::open(&cx.dirs.cache).map_err(|e| e.to_diagnostic())?;
    let cache = LakeCache::new(lake_cache_dir(&cx)?);
    let done = Unstager::new(&store, cache)
        .profile(profile)
        .overwrite(args.force_overwrite)
        .unstage(
            &staging,
            &loaded.map,
            &OutputsOrigin {
                package: &package,
                service: args.service.as_deref(),
                scope: scope.as_ref(),
            },
        )
        .map_err(|e| e.to_diagnostic())?;
    out.event(
        &Event::new("cache_unstage", out.elapsed_ms())
            .field("package", package.as_str())
            .field("artifacts", done.artifacts)
            .field("placed", done.placed)
            .field("kept", done.kept)
            .field("bytes", done.bytes)
            .field("outputs", done.outputs)
            .field("outputs_kept", done.outputs_kept),
    );
    out.summary(&format!(
        "{package}: unstaged {} ({}), {} in the cache before; wrote {}",
        format::count(done.placed as u64, "artifact", "artifacts"),
        format::bytes(done.bytes),
        done.kept,
        format::count(done.outputs as u64, "outputs file", "outputs files"),
    ));
    Ok(())
}

pub(crate) fn read_manifest(root: &Path) -> Result<Manifest, Diagnostic> {
    let path = root.join("lake-manifest.json");
    let bytes = std::fs::read(&path).map_err(|e| {
        Diagnostic::new(Code::NoProject, format!("cannot read `{}`", path.display()))
            .cause(e.to_string())
            .hint("Run the command in a Lake project after `lake update`")
    })?;
    zan_manifest::parse(&bytes).map_err(|e| e.to_diagnostic("lake-manifest.json"))
}

/// Lake's `cacheScope` of the root package.
pub(crate) fn root_name(manifest: &Manifest) -> Result<String, Diagnostic> {
    if manifest.name.is_anonymous() {
        return Err(Diagnostic::new(
            Code::ManifestUnreadable,
            "lake-manifest.json has no package name",
        )
        .hint("Run `lake update` with a newer Lake, or give the package name"));
    }
    Ok(manifest.name.to_string_unescaped())
}

/// The package that `spec` names, as Lake's `parsePackageSpec`: the root
/// or a package of the manifest.
pub(crate) fn find_package(manifest: &Manifest, spec: &str) -> Result<String, Diagnostic> {
    // Lake's `stringToLegalOrSimpleName`.
    let parsed = Name::parse(spec);
    let wanted = if parsed.is_anonymous() {
        Name::from_strs([spec])
    } else {
        parsed
    };
    std::iter::once(&manifest.name)
        .chain(manifest.packages.iter().map(|p| &p.name))
        .find(|name| **name == wanted)
        .map(Name::to_string_unescaped)
        .ok_or_else(|| Diagnostic::new(Code::UnknownPackage, format!("unknown package `{spec}`")))
}

/// The scope from `--scope` or `--repo`.
fn scope_arg(args: &CacheUnstageArgs) -> Result<Option<Scope>, Diagnostic> {
    if let Some(repo) = &args.repo {
        check_repo(repo).map_err(|message| Diagnostic::new(Code::SettingInvalid, message))?;
        return Ok(Some(Scope::Repo(repo.clone())));
    }
    Ok(args.scope.clone().map(Scope::Str))
}

/// Lake's `validateRepo?`: a GitHub repository name `owner/name`.
pub(crate) fn check_repo(repo: &str) -> Result<(), String> {
    if !repo
        .chars()
        .all(|c| c.is_alphanumeric() || matches!(c, '-' | '_' | '.' | '/'))
    {
        return Err("invalid characters in repository name".to_owned());
    }
    match repo.split('/').collect::<Vec<_>>().as_slice() {
        [owner, name] => {
            if owner.len() > 39 {
                return Err(
                    "invalid repository name; owner must be at most 39 characters long".to_owned(),
                );
            }
            if name.len() > 100 {
                return Err(
                    "invalid repository name; name must be at most 100 characters long".to_owned(),
                );
            }
            Ok(())
        }
        _ => Err("invalid repository name; must contain exactly one '/'".to_owned()),
    }
}

/// Find `--service` as Lake's `findCacheService?`: in the Lake system
/// configuration, then in the packages. zan reads the `lakefile.toml` of
/// the root and of the Git dependencies.
fn find_service(root: &Path, name: &str) -> Result<Service, Diagnostic> {
    let lookup = |name: &str| std::env::var(name).ok();
    let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
        .filter(|h| !h.is_empty())
        .map(std::path::PathBuf::from);
    let env = LakeEnv::from_lookup(lookup, home.as_deref());
    let services = Services::load(env.lake_config.as_deref(), &env.reservoir_api)
        .map_err(|e| e.to_diagnostic())?;
    let mut caches = Vec::new();
    let toml = root.join(DEFAULT_CONFIG_FILE).with_extension("toml");
    if let Ok(text) = std::fs::read_to_string(&toml) {
        caches.push(
            PackageCache::parse(&toml.display().to_string(), &text)
                .map_err(|e| e.to_diagnostic())?,
        );
    }
    caches.extend(read_packages(root, &[])?.into_iter().map(|p| p.cache));
    services
        .find(name, &caches)
        .cloned()
        .map_err(|e| e.to_diagnostic())
}

/// Lake v4.37's `validateScopeCore`.
pub(crate) fn check_scope(service: &Service, scope: Option<&Scope>) -> Result<(), Diagnostic> {
    let message = match (service.has_package_scopes(), scope.is_some()) {
        (true, false) => "service requires `--scope` or `--repo` to be set",
        (false, true) => "service does not support `--scope` or `--repo`",
        _ => return Ok(()),
    };
    Err(Diagnostic::new(Code::SettingInvalid, message))
}

/// Whether the Lake of the active toolchain is v4.37 or later. That Lake
/// writes `"scope": false` when `unstage` has no `--scope`, and checks the
/// scope against the service. zan does not resolve a channel, because
/// that can need the network. A channel, a nightly or an unknown
/// toolchain counts as new.
fn writes_unset_scope(cx: &Context, global: &GlobalArgs) -> bool {
    let Ok(settings) = Settings::load(&cx.dirs) else {
        return true;
    };
    let zan_toolchain = std::env::var("ZAN_TOOLCHAIN").ok();
    let elan_toolchain = std::env::var("ELAN_TOOLCHAIN").ok();
    let request = Request {
        argument: global.toolchain.as_deref(),
        zan_toolchain: zan_toolchain.as_deref(),
        elan_toolchain: elan_toolchain.as_deref(),
        cwd: &cx.cwd,
    };
    match zan_toolchain::active(&request, &cx.dirs, &settings) {
        Ok(resolution) => is_v4_37_or_later(&resolution.active.name),
        Err(_) => true,
    }
}

fn is_v4_37_or_later(name: &ToolchainName) -> bool {
    let ToolchainName::Remote(remote) = name else {
        return true;
    };
    if remote.channel.is_some() {
        return true;
    }
    match LeanRelease::parse(&remote.release) {
        LeanRelease::Version { major, minor, .. } => (major, minor) >= (4, 37),
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn toolchain(name: &str) -> ToolchainName {
        zan_version::parse_resolved(name).unwrap()
    }

    /// The version trap: Lake v4.36 omits the `scope` key, and Lake v4.37
    /// and later write `"scope": false`. See also the test of
    /// `write_outputs_with` in `zan-cache-lake`.
    #[test]
    fn scope_key_depends_on_the_lake_version() {
        for old in [
            "leanprover/lean4:v4.36.0",
            "leanprover/lean4:v4.36.1-rc1",
            "leanprover/lean4:v4.30.0",
        ] {
            assert!(!is_v4_37_or_later(&toolchain(old)), "{old}");
        }
        for new in [
            "leanprover/lean4:v4.37.0-rc1",
            "leanprover/lean4:v4.37.1",
            "leanprover/lean4:v4.38.0-rc2",
            "leanprover/lean4:v5.0.0",
            "leanprover/lean4-nightly:nightly-2026-12-20",
        ] {
            assert!(is_v4_37_or_later(&toolchain(new)), "{new}");
        }
    }

    #[test]
    fn repository_names_as_lake_checks_them() {
        assert!(check_repo("leanprover-community/mathlib4").is_ok());
        assert!(check_repo("a.b/c_d-e").is_ok());
        for bad in [
            "mathlib4",
            "a/b/c",
            "a b/c",
            "a/b?",
            &format!("{}/x", "o".repeat(40)),
        ] {
            assert!(check_repo(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn scope_must_match_the_service() {
        let scoped = Service::s3(Some("s".into()), "https://a", "https://r", true);
        let flat = Service::s3(Some("f".into()), "https://a", "https://r", false);
        let scope = Scope::Str("o/p".into());
        assert!(check_scope(&scoped, Some(&scope)).is_ok());
        assert!(check_scope(&scoped, None).is_err());
        assert!(check_scope(&flat, None).is_ok());
        assert!(check_scope(&flat, Some(&scope)).is_err());
    }
}
