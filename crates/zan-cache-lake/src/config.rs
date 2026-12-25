//! Find the cache services as Lake does.
//!
//! Lake knows the services from three places:
//!
//! - the Lake system configuration, `LAKE_CONFIG` or `~/.lake/config.toml`,
//!   with `[cache] defaultService` and `[[cache.service]]` tables,
//! - the `[[cache_service]]` tables in the `lakefile.toml` of each package,
//! - the old `LAKE_CACHE_ARTIFACT_ENDPOINT` and
//!   `LAKE_CACHE_REVISION_ENDPOINT` environment variables.
//!
//! The service named `reservoir` is always known.
//!
//! ```
//! use zan_cache_lake::config::Services;
//!
//! let text = r#"
//! [cache]
//! defaultService = "mathlib"
//!
//! [[cache.service]]
//! name = "mathlib"
//! kind = "s3"
//! artifactEndpoint = "https://lakecache.mathlib.org/artifacts/"
//! revisionEndpoint = "https://lakecache.mathlib.org/revisions"
//! "#;
//! let services = Services::parse("config.toml", text, "https://r.example/api/v1").unwrap();
//! assert_eq!(services.default_service().name.as_deref(), Some("mathlib"));
//! assert!(services.get("reservoir").unwrap().is_reservoir());
//! ```

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use toml_edit::{DocumentMut, Item, TableLike};

use crate::error::Error;
use crate::service::{Endpoints, Service, trim_slash};

/// The warning that Lake gives when the environment variables set the
/// service.
pub const ENDPOINT_DEPRECATION: &str =
    "configuring the cache service via environment variables is deprecated; use --service instead";

/// The settings that Lake reads from the environment for the cache.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LakeEnv {
    /// The Reservoir API, from [`zan_reservoir::api_url`].
    pub reservoir_api: String,
    /// The Lake system configuration file: `LAKE_CONFIG`, else
    /// `~/.lake/config.toml`.
    pub lake_config: Option<PathBuf>,
    /// `LAKE_CACHE_ARTIFACT_ENDPOINT`.
    pub artifact_endpoint: Option<String>,
    /// `LAKE_CACHE_REVISION_ENDPOINT`.
    pub revision_endpoint: Option<String>,
    /// `LAKE_CACHE_SERVICE`: the name of the service that the two
    /// endpoints make.
    pub service_name: Option<String>,
}

impl LakeEnv {
    /// Read the settings with `lookup`, for example
    /// `|name| std::env::var(name).ok()`. `home` is the home directory of
    /// the user.
    ///
    /// ```
    /// use std::path::Path;
    /// use zan_cache_lake::config::LakeEnv;
    ///
    /// let env = LakeEnv::from_lookup(
    ///     |name| (name == "RESERVOIR_API_BASE_URL").then(|| "http://localhost:3000/api/".into()),
    ///     Some(Path::new("/home/u")),
    /// );
    /// assert_eq!(env.reservoir_api, "http://localhost:3000/api/v1");
    /// assert_eq!(env.lake_config.unwrap(), Path::new("/home/u/.lake/config.toml"));
    /// ```
    pub fn from_lookup(lookup: impl Fn(&str) -> Option<String>, home: Option<&Path>) -> Self {
        let reservoir_api = zan_reservoir::api_url(&lookup);
        let lake_config = lookup("LAKE_CONFIG")
            .map(PathBuf::from)
            .or_else(|| home.map(|h| h.join(".lake").join("config.toml")));
        Self {
            reservoir_api,
            lake_config,
            artifact_endpoint: lookup("LAKE_CACHE_ARTIFACT_ENDPOINT").map(trim_slash),
            revision_endpoint: lookup("LAKE_CACHE_REVISION_ENDPOINT").map(trim_slash),
            service_name: lookup("LAKE_CACHE_SERVICE").map(|s| s.trim_ascii().to_owned()),
        }
    }

    /// The download service of the old environment variables, as Lake's
    /// `cache get` makes it. It is `None` if neither endpoint is set. The
    /// caller gives the [`ENDPOINT_DEPRECATION`] warning if the result is
    /// not `Ok(None)`.
    ///
    /// # Errors
    ///
    /// Only one of the two endpoints is set.
    pub fn download_service(&self) -> Result<Option<Service>, Error> {
        match (&self.artifact_endpoint, &self.revision_endpoint) {
            (None, None) => Ok(None),
            (Some(artifacts), Some(revisions)) => Ok(Some(Service {
                name: self.service_name.clone(),
                endpoints: Endpoints::S3 {
                    artifacts: artifacts.clone(),
                    revisions: revisions.clone(),
                    package_scopes: true,
                },
            })),
            (artifacts, revisions) => Err(Error::Config {
                file: "environment".to_owned(),
                message: format!(
                    "invalid endpoint configuration:\
                     \n  LAKE_CACHE_ARTIFACT_ENDPOINT={}\
                     \n  LAKE_CACHE_REVISION_ENDPOINT={}\n\
                     To use `cache get` with a custom endpoint, both environment variables \
                     must be set to non-empty strings. To use Reservoir, neither should be set.",
                    artifacts.as_deref().unwrap_or(""),
                    revisions.as_deref().unwrap_or("")
                ),
            }),
        }
    }
}

/// The services of the Lake system configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Services {
    by_name: BTreeMap<String, Service>,
    default: String,
    upload: Option<String>,
}

impl Services {
    /// Only the built-in `reservoir` service at `reservoir_api`. Lake uses
    /// this when there is no system configuration file.
    pub fn builtin(reservoir_api: &str) -> Self {
        let mut services = BTreeMap::new();
        services.insert("reservoir".to_owned(), Service::reservoir(reservoir_api));
        Self {
            by_name: services,
            default: "reservoir".to_owned(),
            upload: None,
        }
    }

    /// Read the system configuration file at `path`. A missing file gives
    /// the built-in services.
    pub fn load(path: Option<&Path>, reservoir_api: &str) -> Result<Self, Error> {
        let Some(path) = path else {
            return Ok(Self::builtin(reservoir_api));
        };
        match std::fs::read_to_string(path) {
            Ok(text) => Self::parse(&path.display().to_string(), &text, reservoir_api),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::builtin(reservoir_api)),
            Err(e) => Err(Error::io("read", path)(e)),
        }
    }

    /// Read the text of a system configuration file. `file` is its name
    /// for the messages.
    pub fn parse(file: &str, text: &str, reservoir_api: &str) -> Result<Self, Error> {
        let config = |message: String| Error::Config {
            file: file.to_owned(),
            message,
        };
        let doc: DocumentMut = text.parse().map_err(|e| config(format!("{e}")))?;
        let cache = doc.get("cache").and_then(Item::as_table_like);
        let mut services = BTreeMap::new();
        if let Some(items) = cache.and_then(|c| c.get("service")) {
            for (name, service) in parse_services(items).map_err(config)? {
                services.insert(name, service);
            }
        }
        let string = |key: &str| -> Result<String, Error> {
            match cache.and_then(|c| c.get(key)) {
                None => Ok(String::new()),
                Some(item) => item
                    .as_str()
                    .map(str::to_owned)
                    .ok_or_else(|| config(format!("`cache.{key}`: expected string"))),
            }
        };
        let default = string("defaultService")?;
        let default = if default.is_empty() {
            "reservoir".to_owned()
        } else if services.contains_key(&default) {
            default
        } else {
            return Err(config(format!(
                "the configured default cache service `{default}` is not defined; \
                 please add a `cache.service` with that name"
            )));
        };
        let upload = string("defaultUploadService")?;
        let upload = if upload.is_empty() {
            None
        } else if services.contains_key(&upload) {
            Some(upload)
        } else {
            return Err(config(format!(
                "the configured default cache upload service `{upload}` is not defined; \
                 please add a `cache.service` with that name"
            )));
        };
        services
            .entry("reservoir".to_owned())
            .or_insert_with(|| Service::reservoir(reservoir_api));
        Ok(Self {
            by_name: services,
            default,
            upload,
        })
    }

    /// The service with this name.
    pub fn get(&self, name: &str) -> Option<&Service> {
        self.by_name.get(name)
    }

    /// The default download service, `cache.defaultService`.
    pub fn default_service(&self) -> &Service {
        &self.by_name[&self.default]
    }

    /// The default upload service, `cache.defaultUploadService`, if the
    /// file sets one.
    pub fn default_upload_service(&self) -> Option<&Service> {
        self.upload.as_ref().map(|name| &self.by_name[name])
    }

    /// The names of the services, in order.
    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.by_name.keys().map(String::as_str)
    }

    /// Find a service by name as Lake's `findCacheService?` does: first in
    /// the system configuration, then in the packages in order.
    ///
    /// # Errors
    ///
    /// No service has this name.
    pub fn find<'s>(
        &'s self,
        name: &str,
        packages: &'s [PackageCache],
    ) -> Result<&'s Service, Error> {
        self.get(name)
            .or_else(|| {
                packages
                    .iter()
                    .find_map(|p| p.services.iter().find(|s| s.name.as_deref() == Some(name)))
            })
            .ok_or_else(|| {
                let mut known: Vec<String> = self.names().map(str::to_owned).collect();
                for p in packages {
                    known.extend(p.services.iter().filter_map(|s| s.name.clone()));
                }
                known.sort();
                known.dedup();
                Error::UnknownService {
                    name: name.to_owned(),
                    known,
                }
            })
    }
}

/// The cache settings of one package, from its `lakefile.toml`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PackageCache {
    /// `downloadCacheService`: the service for `cache get` of this
    /// package.
    pub download_service: Option<String>,
    /// The `[[cache_service]]` tables.
    pub services: Vec<Service>,
    /// `platformIndependent = true`: the outputs are the same on each
    /// platform, so the request has no platform.
    pub platform_independent: bool,
    /// `fixedToolchain` or `bootstrap`: the request has no toolchain.
    pub no_toolchain: bool,
}

impl PackageCache {
    /// Read the cache settings of a `lakefile.toml`. `file` is its name for
    /// the messages. A `lakefile.lean` cannot be read this way, so the
    /// caller uses [`PackageCache::default`] for it.
    ///
    /// ```
    /// let text = "name = \"p\"\nplatformIndependent = true\ndownloadCacheService = \"m\"\n";
    /// let pkg = zan_cache_lake::config::PackageCache::parse("lakefile.toml", text).unwrap();
    /// assert!(pkg.platform_independent);
    /// assert_eq!(pkg.download_service.as_deref(), Some("m"));
    /// ```
    pub fn parse(file: &str, text: &str) -> Result<Self, Error> {
        let config = |message: String| Error::Config {
            file: file.to_owned(),
            message,
        };
        let doc: DocumentMut = text.parse().map_err(|e| config(format!("{e}")))?;
        let flag = |key: &str| -> Result<bool, Error> {
            match doc.get(key) {
                None => Ok(false),
                Some(item) => item
                    .as_bool()
                    .ok_or_else(|| config(format!("`{key}`: expected boolean"))),
            }
        };
        let download_service = match doc.get("downloadCacheService") {
            None => None,
            Some(item) => Some(
                item.as_str()
                    .map(str::to_owned)
                    .ok_or_else(|| config("`downloadCacheService`: expected string".to_owned()))?,
            ),
        };
        let services = match doc.get("cache_service") {
            None => Vec::new(),
            Some(items) => parse_services(items)
                .map_err(config)?
                .into_iter()
                .map(|(_, s)| s)
                .collect(),
        };
        Ok(Self {
            download_service,
            services,
            platform_independent: flag("platformIndependent")?,
            no_toolchain: flag("fixedToolchain")? || flag("bootstrap")?,
        })
    }
}

/// Read an array of service tables. A later table with the same name
/// replaces an earlier one, as in Lake's `NameMap`.
fn parse_services(item: &Item) -> Result<Vec<(String, Service)>, String> {
    let tables: Vec<&dyn TableLike> = if let Some(array) = item.as_array_of_tables() {
        array.iter().map(|t| t as &dyn TableLike).collect()
    } else if let Some(array) = item.as_array() {
        array
            .iter()
            .map(|v| {
                v.as_inline_table()
                    .map(|t| t as &dyn TableLike)
                    .ok_or_else(|| "cache service: expected table".to_owned())
            })
            .collect::<Result<_, _>>()?
    } else {
        return Err("cache service: expected array".to_owned());
    };
    let mut out: Vec<(String, Service)> = Vec::new();
    for table in tables {
        let service = parse_service(table)?;
        let name = service.name.clone().unwrap_or_default();
        out.retain(|(n, _)| *n != name);
        out.push((name, service));
    }
    Ok(out)
}

fn parse_service(table: &dyn TableLike) -> Result<Service, String> {
    let string = |key: &str| -> Result<Option<String>, String> {
        match table.get(key) {
            None => Ok(None),
            Some(item) => item
                .as_str()
                .map(|s| Some(s.to_owned()))
                .ok_or_else(|| format!("`{key}`: expected string")),
        }
    };
    let name = string("name")?.ok_or("cache service: missing required key `name`")?;
    let kind = match string("type")? {
        Some(kind) => kind,
        None => string("kind")?.ok_or("cache service: missing required key `kind`")?,
    };
    let url = |key: &str| -> Result<String, String> {
        let url = string(key)?.unwrap_or_default();
        if url.is_empty() {
            Err(format!(
                "cache service `{name}` is missing required key `{key}`"
            ))
        } else {
            Ok(trim_slash(url))
        }
    };
    let endpoints = match kind.as_str() {
        "reservoir" => Endpoints::Reservoir {
            api: url("apiEndpoint")?,
        },
        "s3" => Endpoints::S3 {
            artifacts: url("artifactEndpoint")?,
            revisions: url("revisionEndpoint")?,
            package_scopes: match table.get("hasPackageScopes") {
                None => true,
                Some(item) => item
                    .as_bool()
                    .ok_or("`hasPackageScopes`: expected boolean")?,
            },
        },
        _ => return Err("expected one of 'reservoir' or 's3'".to_owned()),
    };
    Ok(Service {
        name: Some(name),
        endpoints,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const API: &str = "https://r/api/v1";

    #[test]
    fn missing_config_gives_reservoir() {
        let services = Services::load(Some(Path::new("/nonexistent/config.toml")), API).unwrap();
        assert_eq!(services.default_service(), &Service::reservoir(API));
        assert_eq!(services.names().collect::<Vec<_>>(), ["reservoir"]);
    }

    #[test]
    fn config_errors_use_lake_messages() {
        let err = |text: &str| {
            Services::parse("c.toml", text, API)
                .unwrap_err()
                .to_string()
        };
        assert_eq!(
            err("[cache]\ndefaultService = \"x\""),
            "c.toml: the configured default cache service `x` is not defined; \
             please add a `cache.service` with that name"
        );
        assert_eq!(
            err("[[cache.service]]\nname = \"x\"\nkind = \"gcs\""),
            "c.toml: expected one of 'reservoir' or 's3'"
        );
        assert_eq!(
            err("[[cache.service]]\nname = \"x\"\ntype = \"s3\"\nartifactEndpoint = \"a\""),
            "c.toml: cache service `x` is missing required key `revisionEndpoint`"
        );
    }

    #[test]
    fn default_upload_service() {
        let text = "[cache]\ndefaultUploadService = \"up\"\n\
                    [[cache.service]]\nname = \"up\"\nkind = \"s3\"\n\
                    artifactEndpoint = \"https://a\"\nrevisionEndpoint = \"https://r\"\n";
        let services = Services::parse("c.toml", text, API).unwrap();
        let up = services.default_upload_service().unwrap();
        assert_eq!(up.name.as_deref(), Some("up"));
        assert_eq!(services.default_service(), &Service::reservoir(API));
        assert!(Services::builtin(API).default_upload_service().is_none());
        let err = Services::parse("c.toml", "[cache]\ndefaultUploadService = \"x\"", API)
            .unwrap_err()
            .to_string();
        assert_eq!(
            err,
            "c.toml: the configured default cache upload service `x` is not defined; \
             please add a `cache.service` with that name"
        );
    }

    #[test]
    fn a_configured_reservoir_replaces_the_builtin() {
        let text = "[[cache.service]]\nname = \"reservoir\"\nkind = \"reservoir\"\n\
                    apiEndpoint = \"http://localhost/api/\"\n";
        let services = Services::parse("c.toml", text, API).unwrap();
        assert_eq!(
            services.default_service().endpoints,
            Endpoints::Reservoir {
                api: "http://localhost/api".into()
            }
        );
    }

    #[test]
    fn find_looks_in_the_packages_after_the_config() {
        let pkg = PackageCache::parse(
            "lakefile.toml",
            "name = \"p\"\nfixedToolchain = true\n\
             [[cache_service]]\nname = \"m\"\nkind = \"s3\"\nartifactEndpoint = \"https://a\"\n\
             revisionEndpoint = \"https://r\"\nhasPackageScopes = false\n",
        )
        .unwrap();
        assert!(pkg.no_toolchain);
        let services = Services::builtin(API);
        let packages = [pkg];
        let found = services.find("m", &packages).unwrap();
        assert!(!found.has_package_scopes());
        let Err(Error::UnknownService { known, .. }) = services.find("z", &packages) else {
            panic!("expected an error");
        };
        assert_eq!(known, ["m", "reservoir"]);
    }

    #[test]
    fn env_endpoints() {
        let env = |pairs: &[(&str, &str)]| {
            let pairs: Vec<(String, String)> = pairs
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect();
            LakeEnv::from_lookup(
                move |name| {
                    pairs
                        .iter()
                        .find(|(k, _)| k == name)
                        .map(|(_, v)| v.clone())
                },
                None,
            )
        };
        assert_eq!(env(&[]).download_service().unwrap(), None);
        assert_eq!(env(&[]).reservoir_api, crate::DEFAULT_RESERVOIR_API);
        let both = env(&[
            ("LAKE_CACHE_ARTIFACT_ENDPOINT", "https://a/"),
            ("LAKE_CACHE_REVISION_ENDPOINT", "https://r"),
            ("LAKE_CACHE_SERVICE", " m "),
        ]);
        let service = both.download_service().unwrap().unwrap();
        assert_eq!(
            service,
            Service::s3(Some("m".into()), "https://a", "https://r", true)
        );
        let one = env(&[("LAKE_CACHE_REVISION_ENDPOINT", "https://r")]);
        assert!(
            one.download_service()
                .unwrap_err()
                .to_string()
                .contains("LAKE_CACHE_REVISION_ENDPOINT=https://r")
        );
    }
}
