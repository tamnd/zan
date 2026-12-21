//! Cache services and their URLs.

use std::fmt::Write as _;

use zan_hash::Hash;

/// The Reservoir API that Lake uses when nothing else is set.
pub const DEFAULT_RESERVOIR_API: &str = "https://reservoir.lean-lang.org/api/v1";

/// The headers that Lake sends with each Reservoir API request.
pub const RESERVOIR_HEADERS: [(&str, &str); 2] = [
    ("x-reservoir-api-version", "1.0.0"),
    ("x-lake-registry-api-version", "0.1.0"),
];

/// Where a service keeps its files.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Endpoints {
    /// A Reservoir API. It answers each request with a redirect to its
    /// storage.
    Reservoir {
        /// The API URL, for example [`DEFAULT_RESERVOIR_API`].
        api: String,
    },
    /// A plain bucket.
    S3 {
        /// The URL of the artifacts.
        artifacts: String,
        /// The URL of the mappings files.
        revisions: String,
        /// Whether the files of each package are under their own scope.
        package_scopes: bool,
    },
}

/// A Lake cache service.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Service {
    /// The name, for example `reservoir`. A service from the old
    /// environment variables can have no name.
    pub name: Option<String>,
    /// The URLs.
    pub endpoints: Endpoints,
}

/// The part of the service URLs that selects a package.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Scope {
    /// The service does not use scopes.
    None,
    /// A scope such as `leanprover-community/batteries`.
    Str(String),
    /// A GitHub repository such as `leanprover-community/batteries`.
    Repo(String),
}

impl Scope {
    /// The scope as text. It is empty for [`Scope::None`].
    pub fn as_str(&self) -> &str {
        match self {
            Scope::None => "",
            Scope::Str(s) | Scope::Repo(s) => s,
        }
    }

    /// The scope in the outputs file: `false` for no scope, else the text.
    pub(crate) fn to_json(&self) -> zan_manifest::json::Value {
        match self {
            Scope::None => zan_manifest::json::Value::Bool(false),
            Scope::Str(s) | Scope::Repo(s) => zan_manifest::json::Value::String(s.clone()),
        }
    }
}

impl Service {
    /// The Reservoir service with the name `reservoir` at `api`.
    pub fn reservoir(api: impl Into<String>) -> Self {
        Self {
            name: Some("reservoir".to_owned()),
            endpoints: Endpoints::Reservoir {
                api: trim_slash(api.into()),
            },
        }
    }

    /// An S3 service. One `/` at the end of each URL is removed, as Lake
    /// does.
    pub fn s3(
        name: Option<String>,
        artifacts: impl Into<String>,
        revisions: impl Into<String>,
        package_scopes: bool,
    ) -> Self {
        Self {
            name,
            endpoints: Endpoints::S3 {
                artifacts: trim_slash(artifacts.into()),
                revisions: trim_slash(revisions.into()),
                package_scopes,
            },
        }
    }

    /// Whether this is a Reservoir service.
    pub fn is_reservoir(&self) -> bool {
        matches!(self.endpoints, Endpoints::Reservoir { .. })
    }

    /// Whether the service needs a scope. Lake asks for `--scope` or
    /// `--repo` in that case. A Reservoir service always has scopes.
    pub fn has_package_scopes(&self) -> bool {
        match self.endpoints {
            Endpoints::Reservoir { .. } => true,
            Endpoints::S3 { package_scopes, .. } => package_scopes,
        }
    }

    /// The URL of one artifact.
    ///
    /// ```
    /// use zan_cache_lake::{Scope, Service};
    /// use zan_hash::Hash;
    ///
    /// let s3 = Service::s3(None, "https://c.example/artifacts/", "https://c.example/r", true);
    /// let scope = Scope::Str("mathlib4/mathlib/leanprover-lean4-v4.38.0".into());
    /// assert_eq!(
    ///     s3.artifact_url(Hash(0xf1f7_16bd_aba9_f17a), &scope),
    ///     "https://c.example/artifacts/mathlib4/mathlib/leanprover-lean4-v4.38.0/f1f716bdaba9f17a.art"
    /// );
    /// ```
    pub fn artifact_url(&self, hash: Hash, scope: &Scope) -> String {
        match &self.endpoints {
            Endpoints::Reservoir { api } => {
                format!("{}/artifacts/{hash}.art", reservoir_base(api, scope))
            }
            Endpoints::S3 { artifacts, .. } => {
                let mut url = artifacts.clone();
                if let Scope::Str(s) | Scope::Repo(s) = scope {
                    append_scope(&mut url, s);
                }
                let _ = write!(url, "/{hash}.art");
                url
            }
        }
    }

    /// The Reservoir URL that turns a list of hashes into download URLs
    /// with one POST. It is `None` for an S3 service.
    pub fn artifact_urls_endpoint(&self, scope: &Scope) -> Option<String> {
        match &self.endpoints {
            Endpoints::Reservoir { api } => {
                Some(format!("{}/artifacts", reservoir_base(api, scope)))
            }
            Endpoints::S3 { .. } => None,
        }
    }

    /// The URL of the mappings file of a Git revision. An empty `platform`
    /// or `toolchain` means none, as Lake's `CachePlatform.none`.
    ///
    /// ```
    /// use zan_cache_lake::{Scope, Service, DEFAULT_RESERVOIR_API};
    ///
    /// let reservoir = Service::reservoir(DEFAULT_RESERVOIR_API);
    /// let scope = Scope::Str("leanprover-community/batteries".into());
    /// assert_eq!(
    ///     reservoir.revision_url("abc", &scope, "x86_64-unknown-linux-gnu", "leanprover/lean4:v4.38.0"),
    ///     "https://reservoir.lean-lang.org/api/v1/packages/leanprover-community/batteries\
    ///      /build-outputs?rev=abc&platform=x86_64-unknown-linux-gnu&toolchain=leanprover%2Flean4%3Av4.38.0"
    /// );
    /// ```
    pub fn revision_url(
        &self,
        rev: &str,
        scope: &Scope,
        platform: &str,
        toolchain: &str,
    ) -> String {
        match &self.endpoints {
            Endpoints::Reservoir { api } => {
                let mut url = format!("{}/build-outputs?rev={rev}", reservoir_base(api, scope));
                if !platform.is_empty() {
                    url.push_str("&platform=");
                    url.push_str(&uri_encode(platform));
                }
                if !toolchain.is_empty() {
                    url.push_str("&toolchain=");
                    url.push_str(&uri_encode(toolchain));
                }
                url
            }
            Endpoints::S3 { revisions, .. } => {
                let mut url = revisions.clone();
                let build_scopes = |url: &mut String| {
                    if !platform.is_empty() {
                        url.push_str("/pt/");
                        url.push_str(&uri_encode(platform));
                    }
                    if !toolchain.is_empty() {
                        url.push_str("/tc/");
                        url.push_str(&uri_encode(&toolchain_dir(toolchain)));
                    }
                };
                match scope {
                    Scope::None => build_scopes(&mut url),
                    Scope::Str(s) => append_scope(&mut url, s),
                    Scope::Repo(s) => {
                        append_scope(&mut url, s);
                        build_scopes(&mut url);
                    }
                }
                let _ = write!(url, "/{rev}.jsonl");
                url
            }
        }
    }

    /// The text that Lake puts before each message about this service and
    /// scope, for example `leanprover-community/batteries: `.
    pub fn caption(&self, scope: &Scope) -> String {
        match (scope, &self.name) {
            (Scope::None, Some(name)) => format!("{name}: "),
            (Scope::None, None) => String::new(),
            (Scope::Str(s) | Scope::Repo(s), _) => format!("{s}: "),
        }
    }
}

fn reservoir_base(api: &str, scope: &Scope) -> String {
    let mut url = api.to_owned();
    match scope {
        Scope::None => {}
        Scope::Str(s) => {
            url.push_str("/packages");
            append_scope(&mut url, s);
        }
        Scope::Repo(s) => {
            url.push_str("/repositories");
            append_scope(&mut url, s);
        }
    }
    url
}

/// `appendScope`: add `/` and the encoded text of each part of the scope.
fn append_scope(url: &mut String, scope: &str) {
    for part in scope.split('/') {
        url.push('/');
        url.push_str(&uri_encode(part));
    }
}

/// Remove one `/` at the end, as Lake does with the service URLs.
pub(crate) fn trim_slash(mut url: String) -> String {
    if url.ends_with('/') {
        url.pop();
    }
    url
}

/// Lake's `uriEncode`: keep ASCII letters, digits and `-_.~`, and write
/// each other byte of the UTF-8 text as `%XX`.
///
/// ```
/// assert_eq!(zan_cache_lake::uri_encode("a b/ü~"), "a%20b%2F%C3%BC~");
/// ```
pub fn uri_encode(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for b in text.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(char::from(b));
        } else {
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

/// Lake's `toolchain2Dir`: the toolchain name as one path segment. `/`
/// becomes `--` and `:` becomes `---`.
///
/// ```
/// assert_eq!(
///     zan_cache_lake::toolchain_dir("leanprover/lean4:v4.38.0-rc2"),
///     "leanprover--lean4---v4.38.0-rc2"
/// );
/// ```
pub fn toolchain_dir(toolchain: &str) -> String {
    toolchain.replace('/', "--").replace(':', "---")
}

/// The platform of this machine as Lean's `System.Platform.target` gives
/// it, for example `x86_64-unknown-linux-gnu`. It is empty on a platform
/// that Lean has no release for.
///
/// The Linux names are the names that Lean gives. The macOS and Windows
/// names are not yet checked against a Lean build.
pub fn host_platform() -> &'static str {
    if cfg!(all(target_arch = "x86_64", target_os = "linux")) {
        "x86_64-unknown-linux-gnu"
    } else if cfg!(all(target_arch = "aarch64", target_os = "linux")) {
        "aarch64-unknown-linux-gnu"
    } else if cfg!(all(target_arch = "aarch64", target_os = "macos")) {
        "arm64-apple-darwin"
    } else if cfg!(all(target_arch = "x86_64", target_os = "macos")) {
        "x86_64-apple-darwin"
    } else if cfg!(all(target_arch = "x86_64", target_os = "windows")) {
        "x86_64-w64-windows-gnu"
    } else {
        ""
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn s3_revision_urls_follow_the_scope() {
        let s3 = Service::s3(None, "https://c/a", "https://c/r/", true);
        let p = "x86_64-unknown-linux-gnu";
        let t = "leanprover/lean4:v4.38.0";
        assert_eq!(
            s3.revision_url("r1", &Scope::None, p, t),
            "https://c/r/pt/x86_64-unknown-linux-gnu/tc/leanprover--lean4---v4.38.0/r1.jsonl"
        );
        assert_eq!(
            s3.revision_url("r1", &Scope::Str("a b/c".into()), p, t),
            "https://c/r/a%20b/c/r1.jsonl"
        );
        assert_eq!(
            s3.revision_url("r1", &Scope::Repo("o/r".into()), p, ""),
            "https://c/r/o/r/pt/x86_64-unknown-linux-gnu/r1.jsonl"
        );
        assert_eq!(
            s3.revision_url("r1", &Scope::None, "", ""),
            "https://c/r/r1.jsonl"
        );
    }

    #[test]
    fn reservoir_urls() {
        let r = Service::reservoir("https://r/api/v1/");
        let repo = Scope::Repo("o/r".into());
        assert_eq!(
            r.artifact_url(Hash(1), &repo),
            "https://r/api/v1/repositories/o/r/artifacts/0000000000000001.art"
        );
        assert_eq!(
            r.artifact_urls_endpoint(&Scope::Str("o/p".into())).unwrap(),
            "https://r/api/v1/packages/o/p/artifacts"
        );
        assert_eq!(
            r.revision_url("abc", &Scope::None, "", ""),
            "https://r/api/v1/build-outputs?rev=abc"
        );
        assert!(r.has_package_scopes());
        assert_eq!(r.caption(&Scope::None), "reservoir: ");
        assert_eq!(r.caption(&repo), "o/r: ");
    }

    #[test]
    fn s3_artifact_url_without_scope() {
        let s3 = Service::s3(Some("m".into()), "https://c/a", "https://c/r", false);
        assert_eq!(
            s3.artifact_url(Hash(0xab), &Scope::None),
            "https://c/a/00000000000000ab.art"
        );
        assert!(s3.artifact_urls_endpoint(&Scope::None).is_none());
        assert!(!s3.has_package_scopes());
    }
}
