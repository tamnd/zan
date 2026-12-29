//! `zan cache get --lake`: download the build outputs of the dependencies
//! from a Lake cache service.
//!
//! This follows the multi-package `lake cache get` of Lake, with one
//! change: the revision of a dependency is its commit in
//! `lake-manifest.json`, so zan does not read the Git history.

use std::path::{Path, PathBuf};

use serde_json::json;
use zan_cache_lake::config::{ENDPOINT_DEPRECATION, LakeEnv, PackageCache, Services};
use zan_cache_lake::{Getter, LakeCache, RevisionQuery, Scope, Service, host_platform};
use zan_cli::args::{CacheGetArgs, GlobalArgs};
use zan_errors::{Code, Diagnostic};
use zan_manifest::{DEFAULT_CONFIG_FILE, DEFAULT_LAKE_DIR, Source};
use zan_output::{Event, format};
use zan_store::Store;
use zan_toolchain::Settings;

use crate::Output;
use crate::active;
use crate::toolchain::Context;

/// One dependency to get.
pub(crate) struct Package {
    name: String,
    scope: String,
    rev: String,
    pub(crate) cache: PackageCache,
    /// The directory of the package.
    pub(crate) dir: PathBuf,
    /// Whether `cache` comes from the `lakefile.toml` that Lake uses. It
    /// is false if there is no such file, or if a `lakefile.lean` is there
    /// too, because Lake then uses the `lakefile.lean`.
    pub(crate) from_toml: bool,
}

/// `zan cache get --lake`.
pub(crate) fn get(
    args: &CacheGetArgs,
    global: &GlobalArgs,
    out: &Output,
) -> Result<(), Diagnostic> {
    let cx = Context::new(global)?;
    let settings = Settings::load(&cx.dirs).map_err(|e| e.to_diagnostic())?;
    let found = active::find(&cx, global.toolchain.as_deref(), &settings)?;
    let toolchain = found.name.to_string();
    zan_workspace::lake_version(Some(&toolchain))?;

    let lookup = |name: &str| std::env::var(name).ok();
    let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
        .filter(|h| !h.is_empty())
        .map(PathBuf::from);
    let env = LakeEnv::from_lookup(lookup, home.as_deref());
    let services = Services::load(env.lake_config.as_deref(), &env.reservoir_api)
        .map_err(|e| e.to_diagnostic())?;
    let packages = read_packages(&cx.cwd, &args.items)?;
    let single = args.items.len() == 1;
    if args.rev.is_some() && !single {
        return Err(Diagnostic::new(
            Code::SettingInvalid,
            "the `--rev` option is not supported for a multi-package `cache get`",
        )
        .hint("Name one package, for example `zan cache get --lake --rev <REV> batteries`"));
    }
    let pkg_caches: Vec<PackageCache> = packages.iter().map(|p| p.cache.clone()).collect();
    let chosen = choose_service(args, &env, &services, &pkg_caches, out)?;
    if !single
        && !chosen
            .as_ref()
            .unwrap_or(services.default_service())
            .is_reservoir()
    {
        return Err(Diagnostic::new(
            Code::SettingInvalid,
            "multi-package `cache get` requires a Reservoir service",
        )
        .hint("Name one package to use a different service"));
    }

    let cache_dir = lake_cache_dir(&cx)?;
    let store = Store::open(&cx.dirs.cache).map_err(|e| e.to_diagnostic())?;
    let client = crate::net::client(global)?;
    let getter = Getter::new(&client, &store, LakeCache::new(cache_dir)).force(args.force);

    let mut failed = Vec::new();
    let mut done = Vec::new();
    for package in &packages {
        let service = match pick_service(package, chosen.as_ref(), &services, &pkg_caches, out) {
            Ok(Some(service)) => service,
            Ok(None) => continue,
            Err(e) => {
                failed.push((package.name.clone(), e));
                continue;
            }
        };
        let Some(query) = revision_query(package, &service, args.rev.as_deref(), &toolchain) else {
            out.note(&format!(
                "{}: skipping non-Reservoir package without its own cache service",
                package.name
            ));
            continue;
        };
        match get_one(&getter, &service, &query, out) {
            Ok(event) => done.push(event.data()),
            Err(e) => failed.push((package.name.clone(), e)),
        }
    }
    out.data(json!({ "packages": done }));
    if failed.is_empty() {
        return Ok(());
    }
    let mut diagnostic = Diagnostic::new(
        failed[0].1.code(),
        "failed to download artifacts for some packages",
    );
    for (name, e) in &failed {
        diagnostic = diagnostic.cause(format!("{name}: {}", e.message()));
        for cause in e.causes() {
            diagnostic = diagnostic.cause(format!("{name}: {cause}"));
        }
        for hint in e.hints() {
            if !diagnostic.hints().contains(hint) {
                diagnostic = diagnostic.hint(hint.clone());
            }
        }
    }
    Err(diagnostic)
}

/// The revision to get for one package. `None` means that the package has
/// no Reservoir scope, so Reservoir cannot have its outputs.
fn revision_query(
    package: &Package,
    service: &Service,
    rev: Option<&str>,
    toolchain: &str,
) -> Option<RevisionQuery> {
    let scope = if service.is_reservoir() {
        if package.scope.is_empty() {
            return None;
        }
        Scope::Str(format!("{}/{}", package.scope, package.name))
    } else {
        Scope::None
    };
    let platform = if package.cache.platform_independent {
        ""
    } else {
        host_platform()
    };
    Some(RevisionQuery {
        rev: rev.unwrap_or(&package.rev).to_owned(),
        scope,
        package: package.name.clone(),
        platform: platform.to_owned(),
        toolchain: if package.cache.no_toolchain {
            String::new()
        } else {
            toolchain.to_owned()
        },
    })
}

/// The service from `--service`, else from the endpoint variables. `None`
/// means that each package uses its own service or the default.
fn choose_service(
    args: &CacheGetArgs,
    env: &LakeEnv,
    services: &Services,
    packages: &[PackageCache],
    out: &Output,
) -> Result<Option<Service>, Diagnostic> {
    if let Some(name) = &args.service {
        // `--service` can also name a service of a package.
        return services
            .find(name, packages)
            .cloned()
            .map(Some)
            .map_err(|e| e.to_diagnostic());
    }
    let from_env = env.download_service().map_err(|e| e.to_diagnostic());
    if !matches!(from_env, Ok(None)) {
        out.warn(ENDPOINT_DEPRECATION);
    }
    from_env
}

/// The Lake cache directory. The `lake` proxy gives Lake the same one.
pub(crate) fn lake_cache_dir(cx: &Context) -> Result<PathBuf, Diagnostic> {
    match std::env::var_os("LAKE_CACHE_DIR") {
        Some(dir) if dir.is_empty() => Err(Diagnostic::new(
            Code::SettingInvalid,
            "`LAKE_CACHE_DIR` is empty, so the Lake cache is off",
        )
        .hint("Unset `LAKE_CACHE_DIR` or set it to a directory")),
        Some(dir) => Ok(PathBuf::from(dir)),
        None => Ok(cx.dirs.cache.join(zan_store::LAKE)),
    }
}

/// The service for one package, as the multi-package `lake cache get`
/// picks it. `None` means skip the package.
fn pick_service(
    package: &Package,
    chosen: Option<&Service>,
    services: &Services,
    packages: &[PackageCache],
    out: &Output,
) -> Result<Option<Service>, Diagnostic> {
    if let Some(service) = chosen {
        return Ok(Some(service.clone()));
    }
    let Some(name) = &package.cache.download_service else {
        return Ok(Some(services.default_service().clone()));
    };
    let service = services
        .find(name, packages)
        .map_err(|e| e.to_diagnostic())?;
    if service.has_package_scopes() && !service.is_reservoir() {
        out.warn(&format!(
            "{}: package's configured download service `{name}` requires a scope; \
             only unscoped services are supported for `downloadCacheService`; \
             ensure the service is configured with `hasPackageScopes = false`",
            package.name
        ));
        return Ok(None);
    }
    Ok(Some(service.clone()))
}

/// Get the artifacts of one package. Gives the event that says what zan did.
fn get_one(
    getter: &Getter<'_>,
    service: &Service,
    query: &RevisionQuery,
    out: &Output,
) -> Result<Event, Diagnostic> {
    let caption = service.caption(&query.scope);
    let fetched = getter
        .fetch_revision(service, query)
        .map_err(|e| e.to_diagnostic())?
        .ok_or_else(|| {
            Diagnostic::new(
                Code::RequestFailed,
                format!("{caption}outputs not found for revision {}", query.rev),
            )
        })?;
    for warning in &fetched.loaded.warnings {
        out.warn(warning);
    }
    let map = &fetched.loaded.map;
    getter
        .write_outputs(service, &query.package, &query.scope, map)
        .map_err(|e| e.to_diagnostic())?;
    let descrs = map.descriptors().map_err(|messages| {
        zan_cache_lake::Error::BadData {
            source: fetched.path.display().to_string(),
            messages,
        }
        .to_diagnostic()
    })?;
    let event = |(artifacts, present, downloaded, bytes): (usize, usize, usize, u64)| {
        Event::new("cache_get", out.elapsed_ms())
            .field("package", query.package.as_str())
            .field("rev", query.rev.as_str())
            .field("artifacts", artifacts)
            .field("present", present)
            .field("downloaded", downloaded)
            .field("bytes", bytes)
    };
    if descrs.is_empty() {
        out.warn(&format!("{}: no artifacts to download", query.package));
        return Ok(event((0, 0, 0, 0)));
    }
    let done = getter
        .download(service, &query.scope, &descrs)
        .map_err(|e| e.to_diagnostic())?;
    let event = event((done.wanted, done.present, done.placed, done.bytes));
    out.event(&event);
    out.summary(&format!(
        "{}: {} downloaded ({}), {} in the cache",
        query.package,
        format::count(done.placed as u64, "artifact", "artifacts"),
        format::bytes(done.bytes),
        done.present
    ));
    Ok(event)
}

/// The Git dependencies in `lake-manifest.json`, with the cache settings
/// of their `lakefile.toml`. `items` selects packages by name.
pub(crate) fn read_packages(root: &Path, items: &[String]) -> Result<Vec<Package>, Diagnostic> {
    let manifest_path = root.join("lake-manifest.json");
    let bytes = std::fs::read(&manifest_path).map_err(|e| {
        Diagnostic::new(
            Code::NoProject,
            format!("cannot read `{}`", manifest_path.display()),
        )
        .cause(e.to_string())
        .hint("Run `zan cache get` in a Lake project after `lake update`")
    })?;
    let manifest =
        zan_manifest::parse(&bytes).map_err(|e| e.to_diagnostic("lake-manifest.json"))?;
    let packages_dir = root.join(
        manifest
            .packages_dir
            .clone()
            .unwrap_or_else(|| format!("{DEFAULT_LAKE_DIR}/packages")),
    );
    for item in items {
        if !manifest
            .packages
            .iter()
            .any(|p| p.name.to_string_unescaped() == *item)
        {
            return Err(Diagnostic::new(
                Code::UnknownPackage,
                format!("`{item}` is not a dependency in lake-manifest.json"),
            ));
        }
    }
    let mut out = Vec::new();
    for entry in &manifest.packages {
        let name = entry.name.to_string_unescaped();
        if !items.is_empty() && !items.contains(&name) {
            continue;
        }
        let Source::Git { rev, sub_dir, .. } = &entry.source else {
            continue;
        };
        let mut dir = packages_dir.join(&name);
        if let Some(sub) = sub_dir {
            dir.push(sub);
        }
        // Only a `lakefile.toml` can be read without Lean. A package with a
        // `lakefile.lean` gets the default settings.
        let config = match entry.config_file.as_str() {
            "" => DEFAULT_CONFIG_FILE,
            file => file,
        };
        let toml = if Path::new(config).extension().is_some() {
            dir.join(config)
        } else {
            dir.join(format!("{config}.toml"))
        };
        // Lake uses the `.lean` file when both files are there.
        let lean_too =
            Path::new(config).extension().is_none() && dir.join(format!("{config}.lean")).is_file();
        let (cache, from_toml) = match std::fs::read_to_string(&toml) {
            Ok(text) if toml.extension().is_some_and(|e| e == "toml") => (
                PackageCache::parse(&toml.display().to_string(), &text)
                    .map_err(|e| e.to_diagnostic())?,
                !lean_too,
            ),
            _ => (PackageCache::default(), false),
        };
        out.push(Package {
            name,
            scope: entry.scope.clone(),
            rev: rev.clone(),
            cache,
            dir,
            from_toml,
        });
    }
    Ok(out)
}
