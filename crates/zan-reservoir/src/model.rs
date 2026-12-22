//! The packages and versions in Reservoir answers.

use std::collections::BTreeMap;

use zan_manifest::json::Value;

use crate::check;

/// A package in the Reservoir index: the part of the answer of
/// `GET {api}/packages/{scope}/{name}` that Lake uses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Package {
    /// The package name, for example `batteries`. It is a valid directory
    /// name (see [`check::dir_name`]).
    pub name: String,
    /// The scope and the name, for example
    /// `leanprover-community/batteries`.
    pub full_name: String,
    /// The first Git source of the package. Lake uses only this one. A
    /// package can have no Git source.
    pub git: Option<GitSource>,
}

/// A Git source of a package.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitSource {
    /// The URL to clone. It is an HTTPS URL with no user name or password.
    pub url: String,
    /// The page of the repository on GitHub, if the source is on GitHub.
    pub github_url: Option<String>,
    /// The default branch, for example `main`. A `require` with a scope
    /// and no version uses it. It is a valid Git ref name.
    pub default_branch: Option<String>,
    /// The directory of the package in the repository, if it is not the
    /// top directory. It is a relative path with no `..`.
    pub sub_dir: Option<String>,
}

/// A version of a package: one entry of the answer of
/// `GET {api}/packages/{scope}/{name}/versions`. Reservoir gives the
/// newest version first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Version {
    /// The version of the package, for example `0.0.0`. Many packages give
    /// `0.0.0` for each revision.
    pub version: String,
    /// The full commit hash.
    pub revision: String,
    /// The Git tag of the revision, if it has one. It is a valid Git ref
    /// name.
    pub tag: Option<String>,
    /// The toolchain of the revision, for example
    /// `leanprover/lean4:v4.38.0-rc2`.
    pub toolchain: Option<String>,
    /// The date of the revision, as Reservoir writes it, for example
    /// `2026-12-20T01:00:28Z`.
    pub date: Option<String>,
}

/// Read a package. The error is the reason, for the message of
/// [`crate::Error::BadData`].
pub(crate) fn package(value: &Value) -> Result<Package, String> {
    let Value::Object(object) = value else {
        return Err("the package is not a JSON object".to_owned());
    };
    let name = required(object, "name")?;
    check::dir_name(&name).map_err(|e| format!("name: {e}"))?;
    let full_name = required(object, "fullName")?;
    check::text(&full_name, 512).map_err(|e| format!("fullName: {e}"))?;
    let sources = match object.get("sources") {
        None | Some(Value::Null) => &[][..],
        Some(Value::Array(items)) => items.as_slice(),
        Some(_) => return Err("sources: expected an array".to_owned()),
    };
    let mut git = None;
    for (i, source) in sources.iter().enumerate() {
        let Value::Object(source) = source else {
            return Err(format!("sources[{i}]: expected an object"));
        };
        // Lake takes the first source with a `gitUrl`.
        if let Some(found) = git_source(source).map_err(|e| format!("sources[{i}].{e}"))? {
            git = Some(found);
            break;
        }
    }
    Ok(Package {
        name,
        full_name,
        git,
    })
}

fn git_source(source: &BTreeMap<String, Value>) -> Result<Option<GitSource>, String> {
    let Some(url) = optional(source, "gitUrl")? else {
        return Ok(None);
    };
    check::https_url(&url).map_err(|e| format!("gitUrl: {e}"))?;
    let github_url = match optional(source, "host")?.as_deref() {
        Some("github") => optional(source, "repoUrl")?,
        _ => None,
    };
    if let Some(page) = &github_url {
        check::https_url(page).map_err(|e| format!("repoUrl: {e}"))?;
    }
    let default_branch = optional(source, "defaultBranch")?;
    if let Some(branch) = &default_branch {
        check::ref_name(branch).map_err(|e| format!("defaultBranch: {e}"))?;
    }
    let sub_dir = optional(source, "subDir")?;
    if let Some(dir) = &sub_dir {
        check::sub_dir(dir).map_err(|e| format!("subDir: {e}"))?;
    }
    Ok(Some(GitSource {
        url,
        github_url,
        default_branch,
        sub_dir,
    }))
}

/// Read a list of versions.
pub(crate) fn versions(value: &Value) -> Result<Vec<Version>, String> {
    let Value::Array(items) = value else {
        return Err("expected an array of versions".to_owned());
    };
    items
        .iter()
        .enumerate()
        .map(|(i, item)| version(item).map_err(|e| format!("version {i}: {e}")))
        .collect()
}

fn version(value: &Value) -> Result<Version, String> {
    let Value::Object(object) = value else {
        return Err("expected an object".to_owned());
    };
    let version = required(object, "version")?;
    check::version(&version)?;
    let revision = required(object, "revision")?;
    check::commit(&revision)?;
    let tag = optional(object, "tag")?;
    if let Some(tag) = &tag {
        check::ref_name(tag).map_err(|e| format!("tag: {e}"))?;
    }
    let toolchain = optional(object, "toolchain")?;
    if let Some(name) = &toolchain {
        check::toolchain(name)?;
    }
    let date = optional(object, "date")?;
    if let Some(date) = &date {
        check::text(date, 64).map_err(|e| format!("date: {e}"))?;
    }
    Ok(Version {
        version,
        revision,
        tag,
        toolchain,
        date,
    })
}

fn required(object: &BTreeMap<String, Value>, key: &str) -> Result<String, String> {
    optional(object, key)?.ok_or_else(|| format!("the field `{key}` is missing"))
}

/// A string field. A missing field and `null` give `None`.
fn optional(object: &BTreeMap<String, Value>, key: &str) -> Result<Option<String>, String> {
    match object.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(format!("{key}: expected a string")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zan_manifest::json;

    fn parse_package(text: &str) -> Result<Package, String> {
        package(&json::parse(text).unwrap())
    }

    #[test]
    fn package_with_sources() {
        let pkg = parse_package(
            r#"{"name": "p", "fullName": "o/p", "sources": [
                {"type": "other"},
                {"type": "git", "host": "github", "repoUrl": "https://github.com/o/p",
                 "gitUrl": "https://github.com/o/p", "defaultBranch": "main", "subDir": "lib"},
                {"gitUrl": "https://second.example/x"}]}"#,
        )
        .unwrap();
        assert_eq!(pkg.name, "p");
        assert_eq!(pkg.full_name, "o/p");
        let git = pkg.git.unwrap();
        assert_eq!(git.url, "https://github.com/o/p");
        assert_eq!(git.github_url.as_deref(), Some("https://github.com/o/p"));
        assert_eq!(git.default_branch.as_deref(), Some("main"));
        assert_eq!(git.sub_dir.as_deref(), Some("lib"));
    }

    #[test]
    fn package_without_git() {
        let pkg = parse_package(r#"{"name": "p", "fullName": "o/p"}"#).unwrap();
        assert_eq!(pkg.git, None);
        let pkg = parse_package(
            r#"{"name": "p", "fullName": "o/p", "sources": [{"host": "gitlab", "repoUrl": "x"}]}"#,
        )
        .unwrap();
        assert_eq!(pkg.git, None);
    }

    #[test]
    fn repo_url_counts_only_on_github() {
        let pkg = parse_package(
            r#"{"name": "p", "fullName": "o/p", "sources": [
                {"host": "gitlab", "repoUrl": "not checked", "gitUrl": "https://g/p"}]}"#,
        )
        .unwrap();
        assert_eq!(pkg.git.unwrap().github_url, None);
    }

    #[test]
    fn bad_packages() {
        let cases = [
            (r"[]", "not a JSON object"),
            (r#"{"fullName": "o/p"}"#, "`name` is missing"),
            (r#"{"name": "p"}"#, "`fullName` is missing"),
            (
                r#"{"name": 1, "fullName": "o/p"}"#,
                "name: expected a string",
            ),
            (
                r#"{"name": "../p", "fullName": "o/p"}"#,
                "name: the name has",
            ),
            (
                r#"{"name": "p", "fullName": "o/p", "sources": {}}"#,
                "sources: expected",
            ),
            (
                r#"{"name": "p", "fullName": "o/p", "sources": [{"gitUrl": "ext::sh -c x"}]}"#,
                "sources[0].gitUrl: the URL has the character ' '",
            ),
            (
                r#"{"name": "p", "fullName": "o/p", "sources": [{"gitUrl": "file:///etc"}]}"#,
                "sources[0].gitUrl: the URL does not start with https://",
            ),
            (
                r#"{"name": "p", "fullName": "o/p", "sources": [
                    {"gitUrl": "https://h/p", "defaultBranch": "--upload-pack=x"}]}"#,
                "sources[0].defaultBranch:",
            ),
            (
                r#"{"name": "p", "fullName": "o/p", "sources": [
                    {"gitUrl": "https://h/p", "subDir": "../../x"}]}"#,
                "sources[0].subDir:",
            ),
            (
                r#"{"name": "p", "fullName": "o/p", "sources": [
                    {"host": "github", "repoUrl": "javascript:x", "gitUrl": "https://h/p"}]}"#,
                "sources[0].repoUrl:",
            ),
        ];
        for (text, want) in cases {
            let e = parse_package(text).unwrap_err();
            assert!(e.contains(want), "{text}: {e}");
        }
    }

    #[test]
    fn versions_from_reservoir() {
        // Two entries of the real answer for batteries, 2026-12-22.
        let text = r#"[
          {"version": "0.0.0", "revision": "d733b2eca872d90737392186b2180126595e9420",
           "date": "2026-12-20T01:00:28Z", "tag": null,
           "toolchain": "leanprover/lean4:v4.38.0-rc2", "platformIndependent": null,
           "license": null, "licenseFiles": ["LICENSE"], "readmeFile": "README.md",
           "dependencies": []},
          {"version": "0.0.0", "revision": "8d2cbd1ac2a9dcd0d6e2dc4b2e8d8c4ba2a87b2c",
           "date": "2026-12-15T10:00:00Z", "tag": "v4.38.0-rc2",
           "toolchain": "leanprover/lean4:v4.38.0-rc2"}]"#;
        let list = versions(&json::parse(text).unwrap()).unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].tag, None);
        assert_eq!(list[0].date.as_deref(), Some("2026-12-20T01:00:28Z"));
        assert_eq!(list[1].tag.as_deref(), Some("v4.38.0-rc2"));
        assert_eq!(
            list[1].toolchain.as_deref(),
            Some("leanprover/lean4:v4.38.0-rc2")
        );
    }

    #[test]
    fn bad_versions() {
        let rev = "d733b2eca872d90737392186b2180126595e9420";
        let cases = [
            ("{}".to_owned(), "expected an array"),
            ("[1]".to_owned(), "version 0: expected an object"),
            (
                format!(r#"[{{"revision": "{rev}"}}]"#),
                "`version` is missing",
            ),
            (
                r#"[{"version": "0.0.0", "revision": "main"}]"#.to_owned(),
                "not a full commit hash",
            ),
            (
                format!(r#"[{{"version": "x", "revision": "{rev}"}}]"#),
                "is not a version",
            ),
            (
                format!(r#"[{{"version": "0.0.0", "revision": "{rev}", "tag": "-x"}}]"#),
                "tag:",
            ),
            (
                format!(r#"[{{"version": "0.0.0", "revision": "{rev}", "toolchain": "a b"}}]"#),
                "not a toolchain name",
            ),
            (
                format!(r#"[{{"version": "0.0.0", "revision": "{rev}", "date": "a\nb"}}]"#),
                "date:",
            ),
        ];
        for (text, want) in cases {
            let e = versions(&json::parse(&text).unwrap()).unwrap_err();
            assert!(e.contains(want), "{text}: {e}");
        }
    }
}
