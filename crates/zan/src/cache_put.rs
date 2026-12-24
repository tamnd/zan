//! `zan cache put` and `zan cache put-staged`: upload build outputs to an
//! S3 cache service, as `lake cache put` and `lake cache put-staged` do.
//!
//! zan finds the upload service as Lake v4.38 does: in the `LAKE_CACHE_*`
//! variables or in the Lake system configuration. Lake does not use the
//! services of the packages for uploads, and zan does not either.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use zan_cache_lake::config::{LakeEnv, PackageCache, Services};
use zan_cache_lake::{
    ArtifactDescr, Artifacts, CacheMap, LakeCache, LakeCacheProfile, MappingsOutcome, Put, Putter,
    Scope, Service, StagingDir, host_platform, toolchain_dir,
};
use zan_cli::args::{CachePutArgs, CachePutStagedArgs, CacheUploadArgs, GlobalArgs};
use zan_errors::{Code, Diagnostic};
use zan_http::Credentials;
use zan_manifest::DEFAULT_CONFIG_FILE;
use zan_output::{Event, format};
use zan_toolchain::Settings;

use crate::Output;
use crate::active;
use crate::cache::{lake_cache_dir, read_packages};
use crate::cache_stage::{check_repo, check_scope, find_package, read_manifest};
use crate::toolchain::Context;

/// The settings of a `lakefile.lean` that change the upload, and that zan
/// cannot read.
const LEAN_SETTINGS: [&str; 3] = ["platformIndependent", "fixedToolchain", "bootstrap"];

/// `zan cache put <mappings>`.
pub(crate) fn put(
    args: &CachePutArgs,
    global: &GlobalArgs,
    out: &Output,
) -> Result<(), Diagnostic> {
    if args.rev.is_some() {
        return Err(Diagnostic::new(
            Code::SettingInvalid,
            "the `--rev` option is not supported for `cache put`",
        )
        .hint(
            "To upload artifacts for another revision, use `zan cache stage` \
             and `zan cache put-staged --rev <REV>`",
        ));
    }
    let cx = Context::new(global)?;
    let package = Package::find(&cx.cwd, args.package.as_deref())?;
    let upload = Upload::from_args(&args.upload)?;
    let mut platform = String::new();
    let mut toolchain = String::new();
    // Only these scopes put the platform and the toolchain in the URL.
    if matches!(upload.scope, Scope::None | Scope::Repo(_)) {
        let cache = package.settings()?;
        if !cache.platform_independent {
            platform = args
                .upload
                .platform
                .clone()
                .unwrap_or_else(|| host_platform().to_owned());
        }
        if !cache.no_toolchain {
            toolchain = default_toolchain(&cx, global)?;
        }
    }
    let rev = package_rev(&package.dir, out)?;

    let mappings = cx.cwd.join(&args.mappings);
    let text = zan_cache_lake::read_mappings(&mappings).map_err(|e| e.to_diagnostic())?;
    let source = args.mappings.display().to_string();
    let descrs = artifacts_of(&source, &text, out)?;
    let cache = LakeCache::new(lake_cache_dir(&cx)?);
    let done = upload.send(
        global,
        &args.upload,
        Artifacts::Cache(&cache),
        &descrs,
        text.as_bytes(),
        &Revision {
            rev: &rev,
            platform: &platform,
            toolchain: &toolchain,
        },
    )?;
    report("cache_put", &rev, &done, out);
    Ok(())
}

/// `zan cache put-staged <dir> --rev <rev>`.
pub(crate) fn put_staged(
    args: &CachePutStagedArgs,
    global: &GlobalArgs,
    out: &Output,
) -> Result<(), Diagnostic> {
    let Some(rev) = args.rev.as_deref() else {
        return Err(Diagnostic::new(
            Code::SettingInvalid,
            "the `--rev` option must be set",
        ));
    };
    let cx = Context::new(global)?;
    let upload = Upload::from_args(&args.upload)?;
    let platform = args.upload.platform.clone().unwrap_or_default();
    let toolchain = global.toolchain.clone().unwrap_or_default();

    let staging = StagingDir::open(cx.cwd.join(&args.dir)).map_err(|e| e.to_diagnostic())?;
    let text = staging.read_outputs().map_err(|e| e.to_diagnostic())?;
    let source = staging.outputs_path().display().to_string();
    let descrs = artifacts_of(&source, &text, out)?;
    let done = upload.send(
        global,
        &args.upload,
        Artifacts::Staging(&staging),
        &descrs,
        text.as_bytes(),
        &Revision {
            rev,
            platform: &platform,
            toolchain: &toolchain,
        },
    )?;
    report("cache_put_staged", rev, &done, out);
    Ok(())
}

/// The package whose outputs `zan cache put` uploads.
struct Package {
    dir: PathBuf,
    /// The settings from a `lakefile.toml`, if zan could read one.
    cache: Option<PackageCache>,
}

impl Package {
    /// The package that `--package` names, else the root package.
    fn find(root: &Path, spec: Option<&str>) -> Result<Self, Diagnostic> {
        let Some(spec) = spec.filter(|s| !s.is_empty()) else {
            let toml = root.join(DEFAULT_CONFIG_FILE).with_extension("toml");
            let cache = match std::fs::read_to_string(&toml) {
                Ok(text) => Some(
                    PackageCache::parse(&toml.display().to_string(), &text)
                        .map_err(|e| e.to_diagnostic())?,
                ),
                Err(_) => None,
            };
            return Ok(Self {
                dir: root.to_path_buf(),
                cache,
            });
        };
        let manifest = read_manifest(root)?;
        let name = find_package(&manifest, spec)?;
        if name == manifest.name.to_string_unescaped() {
            return Self::find(root, None);
        }
        let package = read_packages(root, std::slice::from_ref(&name))?
            .into_iter()
            .next()
            .ok_or_else(|| {
                Diagnostic::new(
                    Code::UnknownPackage,
                    format!("`{name}` is not a Git dependency"),
                )
                .hint(
                    "`zan cache put` uploads the outputs of the root package or of a Git \
                     dependency. Use `zan cache stage` and `zan cache put-staged` for others",
                )
            })?;
        Ok(Self {
            cache: package.from_toml.then_some(package.cache),
            dir: package.dir,
        })
    }

    /// The cache settings of the package. A `lakefile.lean` gets the
    /// default settings, if it does not name a setting that changes the
    /// upload. zan cannot run Lean to read such a setting.
    fn settings(&self) -> Result<PackageCache, Diagnostic> {
        if let Some(cache) = &self.cache {
            return Ok(cache.clone());
        }
        let lean = self.dir.join(DEFAULT_CONFIG_FILE).with_extension("lean");
        let text = std::fs::read_to_string(&lean).map_err(|e| {
            Diagnostic::new(
                Code::NoProject,
                format!("cannot read the lakefile in `{}`", self.dir.display()),
            )
            .cause(e.to_string())
            .hint("Run `zan cache put` in a Lake project")
        })?;
        if let Some(name) = LEAN_SETTINGS.iter().find(|name| text.contains(**name)) {
            return Err(Diagnostic::new(
                Code::SettingInvalid,
                format!(
                    "`{}` names `{name}`, and zan cannot read this setting from a `lakefile.lean`",
                    lean.display()
                ),
            )
            .cause("the setting decides if the upload has a platform and a toolchain")
            .hint(
                "Use `--scope`, or use `zan cache stage` and then `zan cache put-staged` \
                 with the `--platform` and `--toolchain` that you want",
            ));
        }
        Ok(PackageCache::default())
    }
}

/// The toolchain of an upload with `zan cache put`: the global
/// `--toolchain`, else `ELAN_TOOLCHAIN`, else the active toolchain. Lake
/// uses its own toolchain at the end.
fn default_toolchain(cx: &Context, global: &GlobalArgs) -> Result<String, Diagnostic> {
    if let Some(name) = &global.toolchain {
        return Ok(name.clone());
    }
    if let Ok(name) = std::env::var("ELAN_TOOLCHAIN") {
        return Ok(name);
    }
    let settings = Settings::load(&cx.dirs).map_err(|e| e.to_diagnostic())?;
    Ok(active::find(cx, None, &settings)?.name.to_string())
}

/// The commit of the package, as Lake's `computePackageRev` finds it.
fn package_rev(dir: &Path, out: &Output) -> Result<String, Diagnostic> {
    let git = |args: &[&str]| {
        Command::new("git")
            .args(args)
            .current_dir(dir)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .map_err(|e| {
                let code = if e.kind() == std::io::ErrorKind::NotFound {
                    Code::GitMissing
                } else {
                    Code::RequestFailed
                };
                Diagnostic::new(code, "zan could not run git").cause(e.to_string())
            })
    };
    let head = git(&["rev-parse", "--verify", "--end-of-options", "HEAD"])?;
    let rev = String::from_utf8_lossy(&head.stdout).trim().to_owned();
    if !head.status.success() || rev.is_empty() {
        return Err(Diagnostic::new(
            Code::GitNotFound,
            format!("the package in `{}` has no Git commit", dir.display()),
        )
        .hint(
            "Commit the package, or use `zan cache stage` and \
             `zan cache put-staged --rev <REV>`",
        ));
    }
    if git(&["diff", "--quiet", "--exit-code", "HEAD"])?
        .status
        .code()
        == Some(1)
    {
        out.warn("package has changes; artifacts will be uploaded for the most recent commit");
    }
    Ok(rev)
}

/// The artifacts that a mappings file names. zan refuses a name whose
/// extension is not plain.
fn artifacts_of(source: &str, text: &str, out: &Output) -> Result<Vec<ArtifactDescr>, Diagnostic> {
    let profile = LakeCacheProfile::default();
    let loaded =
        CacheMap::parse(source, text, profile.cache_map_schema).map_err(|e| e.to_diagnostic())?;
    for warning in &loaded.warnings {
        out.warn(warning);
    }
    let bad = |messages: Vec<String>| {
        zan_cache_lake::Error::BadData {
            source: source.to_owned(),
            messages,
        }
        .to_diagnostic()
    };
    let descrs = loaded.map.descriptors().map_err(bad)?;
    let messages: Vec<String> = descrs
        .iter()
        .filter(|descr| !descr.is_plain())
        .map(|descr| {
            format!(
                "unsupported output: the file extension of `{descr}` is not plain, \
                 so zan does not upload it"
            )
        })
        .collect();
    if messages.is_empty() {
        Ok(descrs)
    } else {
        Err(bad(messages))
    }
}

/// The parts of the name of the mappings file on the service.
struct Revision<'a> {
    rev: &'a str,
    platform: &'a str,
    toolchain: &'a str,
}

/// The service, the key and the scope of an upload.
struct Upload {
    service: Service,
    credentials: Credentials,
    scope: Scope,
}

impl Upload {
    /// Choose the service as Lake's `computeUploadService` does, and check
    /// the scope as Lake's `validateScope` does.
    fn from_args(args: &CacheUploadArgs) -> Result<Self, Diagnostic> {
        let lookup = |name: &str| std::env::var(name).ok();
        let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
            .filter(|h| !h.is_empty())
            .map(PathBuf::from);
        let env = LakeEnv::from_lookup(lookup, home.as_deref());
        let services = Services::load(env.lake_config.as_deref(), &env.reservoir_api)
            .map_err(|e| e.to_diagnostic())?;
        // Lake trims the key, and an empty key is still a key.
        let key = std::env::var("LAKE_CACHE_KEY")
            .ok()
            .map(|key| key.trim_ascii().to_owned());
        let service = upload_service(args.service.as_deref(), &env, &services, key.is_some())?;
        let token = std::env::var("LAKE_CACHE_SESSION_TOKEN").ok();
        let credentials = key
            .as_deref()
            .and_then(|key| Credentials::from_user(key, token.as_deref()))
            .ok_or_else(|| {
                Diagnostic::new(
                    Code::SettingInvalid,
                    "`LAKE_CACHE_KEY` must have the form `ID:SECRET`",
                )
                .hint("Set `LAKE_CACHE_KEY` to the access key ID, a colon, and the secret key")
            })?;
        let scope = scope_arg(args)?;
        check_scope(&service, scope.as_ref())?;
        Ok(Self {
            service,
            credentials,
            scope: scope.unwrap_or(Scope::None),
        })
    }

    /// Upload the artifacts and then the mappings file.
    fn send(
        self,
        global: &GlobalArgs,
        args: &CacheUploadArgs,
        artifacts: Artifacts<'_>,
        descrs: &[ArtifactDescr],
        mappings: &[u8],
        revision: &Revision<'_>,
    ) -> Result<Put, Diagnostic> {
        check_rev(revision.rev)?;
        if !revision.platform.is_empty() {
            check_part("platform", revision.platform)?;
        }
        if !revision.toolchain.is_empty() {
            check_part("toolchain", &toolchain_dir(revision.toolchain))?;
        }
        let url = self.service.revision_url(
            revision.rev,
            &self.scope,
            revision.platform,
            revision.toolchain,
        );
        let client = crate::net::client(global)?;
        Putter::new(&client, self.credentials)
            .overwrite(args.force_overwrite)
            .max_transfers(args.max_transfers)
            .put(
                &self.service,
                &self.scope,
                artifacts,
                descrs,
                mappings,
                &url,
            )
            .map_err(|e| e.to_diagnostic())
    }
}

/// The upload service, as Lake's `computeUploadService` picks it.
/// `has_key` tells if `LAKE_CACHE_KEY` is set.
fn upload_service(
    name: Option<&str>,
    env: &LakeEnv,
    services: &Services,
    has_key: bool,
) -> Result<Service, Diagnostic> {
    let service = if let Some(name) = name {
        services
            .get(name)
            .cloned()
            .ok_or_else(|| service_not_found(name, services))?
    } else {
        match (&env.artifact_endpoint, &env.revision_endpoint) {
            (Some(artifacts), Some(revisions)) if has_key => {
                return Ok(Service::s3(None, artifacts, revisions, true));
            }
            (None, None) => services.default_upload_service().cloned().ok_or_else(|| {
                Diagnostic::new(
                    Code::SettingInvalid,
                    "no default upload service configured; the `--service` option must be set",
                )
            })?,
            (artifacts, revisions) => {
                return Err(Diagnostic::new(
                    Code::SettingInvalid,
                    format!(
                        "invalid endpoint configuration:\
                         \n  LAKE_CACHE_KEY is {}\
                         \n  LAKE_CACHE_ARTIFACT_ENDPOINT={}\
                         \n  LAKE_CACHE_REVISION_ENDPOINT={}\n\
                         To upload, these environment variables must be set to non-empty strings.",
                        if has_key { "set" } else { "unset" },
                        artifacts.as_deref().unwrap_or(""),
                        revisions.as_deref().unwrap_or("")
                    ),
                ));
            }
        }
    };
    if service.is_reservoir() {
        return Err(Diagnostic::new(
            Code::SettingInvalid,
            "Reservoir services do not support uploads",
        ));
    }
    if !has_key {
        return Err(Diagnostic::new(
            Code::AuthRequired,
            "uploads require an authentication key configured through `LAKE_CACHE_KEY`",
        )
        .hint("Set `LAKE_CACHE_KEY` to `ID:SECRET` of the S3 access key"));
    }
    Ok(service)
}

/// Lake's message for an unknown upload service, with the limit that Lake
/// and zan share.
fn service_not_found(name: &str, services: &Services) -> Diagnostic {
    let names: Vec<&str> = services
        .names()
        .filter(|n| services.get(n).is_some_and(|s| !s.is_reservoir()))
        .collect();
    let message = if names.is_empty() {
        format!("service not found `{name}`; no upload services configured")
    } else {
        let mut message = format!("service not found `{name}`; available services:");
        for n in names {
            message.push_str("\n  ");
            message.push_str(n);
        }
        message
    };
    Diagnostic::new(Code::SettingInvalid, message).hint(
        "For uploads, zan (like Lake) looks for `--service` only in the Lake system \
         configuration (`LAKE_CONFIG` or `~/.lake/config.toml`). It does not use the \
         services of `lakefile.lean`, `lakefile.toml` or the dependencies",
    )
}

/// The scope from `--scope` or `--repo`. zan refuses a part that is empty,
/// `.` or `..`, because the part becomes a part of a URL path.
fn scope_arg(args: &CacheUploadArgs) -> Result<Option<Scope>, Diagnostic> {
    let scope = if let Some(repo) = &args.repo {
        check_repo(repo).map_err(|message| Diagnostic::new(Code::SettingInvalid, message))?;
        Scope::Repo(repo.clone())
    } else if let Some(scope) = &args.scope {
        Scope::Str(scope.clone())
    } else {
        return Ok(None);
    };
    for part in scope.as_str().split('/') {
        check_part("scope", part)?;
    }
    Ok(Some(scope))
}

/// Refuse a part of a URL path that is empty, `.` or `..`.
fn check_part(what: &str, part: &str) -> Result<(), Diagnostic> {
    if matches!(part, "" | "." | "..") {
        return Err(Diagnostic::new(
            Code::SettingInvalid,
            format!("the {what} has an empty part, `.` or `..`"),
        ));
    }
    Ok(())
}

/// Refuse a revision that is not a plain name, because it becomes a part
/// of a URL path.
fn check_rev(rev: &str) -> Result<(), Diagnostic> {
    let plain = !rev.is_empty()
        && !rev.starts_with('.')
        && !rev.contains("..")
        && rev
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
    if plain {
        Ok(())
    } else {
        Err(Diagnostic::new(
            Code::SettingInvalid,
            format!("`{rev}` is not a revision that zan can upload"),
        )
        .hint("Use a Git commit hash or a name of letters, digits, `.`, `_` and `-`"))
    }
}

/// Tell what an upload did.
fn report(event: &str, rev: &str, done: &Put, out: &Output) {
    let mappings = match done.mappings {
        MappingsOutcome::Uploaded => "uploaded",
        MappingsOutcome::Replaced => "replaced",
        MappingsOutcome::Same => "same",
        MappingsOutcome::Different => "different",
        MappingsOutcome::NotCompared { .. } => "not_compared",
    };
    out.event(
        &Event::new(event, out.elapsed_ms())
            .field("rev", rev)
            .field("artifacts", done.artifacts)
            .field("uploaded", done.uploaded)
            .field("present", done.present)
            .field("bytes", done.bytes)
            .field("mappings", mappings),
    );
    match done.mappings {
        MappingsOutcome::Uploaded | MappingsOutcome::Replaced => {}
        MappingsOutcome::Same => {
            out.note(&format!(
                "the mappings for {rev} are already there, and they are the same"
            ));
        }
        MappingsOutcome::Different => out.warn(&format!(
            "the mappings for {rev} are already there and different; zan did not replace \
             them (use `--force-overwrite` to replace them)"
        )),
        MappingsOutcome::NotCompared { status } => out.warn(&format!(
            "the mappings for {rev} are already there; zan could not read them to compare \
             (HTTP {status}) and did not replace them (use `--force-overwrite` to replace them)"
        )),
    }
    out.summary(&format!(
        "{rev}: uploaded {} ({}), {} there before; mappings {}",
        format::count(done.uploaded as u64, "artifact", "artifacts"),
        format::bytes(done.bytes),
        done.present,
        mappings.replace('_', " ")
    ));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(artifacts: Option<&str>, revisions: Option<&str>) -> LakeEnv {
        LakeEnv {
            reservoir_api: "https://reservoir.example/api/v1".into(),
            lake_config: None,
            artifact_endpoint: artifacts.map(str::to_owned),
            revision_endpoint: revisions.map(str::to_owned),
            service_name: None,
        }
    }

    fn message(result: Result<Service, Diagnostic>) -> String {
        result.unwrap_err().message().to_owned()
    }

    #[test]
    fn upload_service_as_lake_picks_it() {
        let none = Services::builtin("https://reservoir.example/api/v1");
        let both = env(Some("https://a"), Some("https://r"));
        let service = upload_service(None, &both, &none, true).unwrap();
        assert!(service.has_package_scopes());
        assert!(
            message(upload_service(None, &both, &none, false)).contains("LAKE_CACHE_KEY is unset")
        );
        let one = env(Some("https://a"), None);
        assert!(message(upload_service(None, &one, &none, true)).contains("invalid endpoint"));
        let neither = env(None, None);
        assert!(message(upload_service(None, &neither, &none, true)).contains("no default upload"));
        assert!(
            message(upload_service(Some("reservoir"), &neither, &none, true))
                .contains("Reservoir services do not support uploads")
        );
        let missing = upload_service(Some("lakefile-only"), &neither, &none, true).unwrap_err();
        assert!(missing.message().contains("no upload services configured"));
        assert!(missing.hints().iter().any(|h| h.contains("lakefile.lean")));
    }

    #[test]
    fn configured_upload_services() {
        let text = "[cache]\ndefaultUploadService = \"up\"\n\
                    [[cache.service]]\nname = \"up\"\nkind = \"s3\"\n\
                    artifactEndpoint = \"https://a\"\nrevisionEndpoint = \"https://r\"\n";
        let services = Services::parse("config.toml", text, "https://reservoir.example").unwrap();
        let neither = env(None, None);
        let service = upload_service(None, &neither, &services, true).unwrap();
        assert_eq!(service.name.as_deref(), Some("up"));
        assert!(
            message(upload_service(None, &neither, &services, false))
                .contains("uploads require an authentication key")
        );
        let other = message(upload_service(Some("x"), &neither, &services, true));
        assert_eq!(other, "service not found `x`; available services:\n  up");
    }

    #[test]
    fn url_parts_must_be_plain() {
        assert!(check_rev("0123abcd").is_ok());
        assert!(check_rev("v4.38.0-rc2").is_ok());
        for bad in ["", "..", ".x", "a/b", "a..b", "a b", "a%2e"] {
            assert!(check_rev(bad).is_err(), "{bad}");
        }
        assert!(check_part("scope", "ok").is_ok());
        for bad in ["", ".", ".."] {
            assert!(check_part("scope", bad).is_err(), "{bad}");
        }
    }
}
