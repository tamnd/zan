//! The packages of `zan add`, as the user wrote them.

use std::fs;
use std::path::{Component, Path, PathBuf};

use zan_cli::args::AddArgs;
use zan_lakefile::{NewRequire, NewSource, Pin};

use super::Error;

/// The scopes of bare names that zan knows, from 8.4.7 of the spec. The
/// name is the one that the package gives itself.
const ALIASES: &[(&str, &str)] = &[
    ("mathlib", "leanprover-community"),
    ("batteries", "leanprover-community"),
    ("aesop", "leanprover-community"),
    ("Qq", "leanprover-community"),
    ("proofwidgets", "leanprover-community"),
    ("plausible", "leanprover-community"),
    ("importGraph", "leanprover-community"),
    ("LeanSearchClient", "leanprover-community"),
    ("Cli", "leanprover"),
    ("verso", "leanprover"),
    ("doc-gen4", "leanprover"),
];

/// The `require` entries that `args` asks for. An entry with no `rev` or
/// `version` gets one from [`super::choose`], except a path.
pub(crate) fn wishes(args: &AddArgs, cwd: &Path, ws: &Path) -> Result<Vec<NewRequire>, Error> {
    let single = args.git.is_some() || args.rev.is_some() || args.path.is_some();
    if single && args.packages.len() != 1 {
        return Err(usage(format!(
            "`--git`, `--rev` and `--path` take one package, and you gave {}",
            args.packages.len()
        )));
    }
    args.packages
        .iter()
        .map(|text| wish(text, args, cwd, ws))
        .collect()
}

/// The entry for one argument.
fn wish(text: &str, args: &AddArgs, cwd: &Path, ws: &Path) -> Result<NewRequire, Error> {
    if is_url(text) {
        if args.git.is_some() || args.path.is_some() || args.scope.is_some() {
            return Err(usage(format!(
                "`{text}` is a URL, so `--git`, `--path` and `--scope` do not apply"
            )));
        }
        return Ok(NewRequire {
            name: name_of_url(text)?,
            source: NewSource::Git {
                url: text.to_owned(),
                rev: args.rev.clone(),
                sub_dir: None,
            },
        });
    }
    let (pkg, req) = match text.split_once('@') {
        Some((pkg, req)) => (pkg, Some(req)),
        None => (text, None),
    };
    let (scope, name) = match pkg.split_once('/') {
        Some((scope, name)) => (Some(scope), name),
        None => (None, pkg),
    };
    let bad_name = name.is_empty() || name.contains('/') || scope.is_some_and(str::is_empty);
    if bad_name || req.is_some_and(str::is_empty) {
        return Err(usage(format!("`{text}` is not a package name")));
    }
    if let Some(dir) = &args.path {
        if scope.is_some() || req.is_some() || args.rev.is_some() || args.scope.is_some() {
            return Err(usage(format!(
                "`--path` takes a name only, as in `zan add {name} --path DIR`"
            )));
        }
        let dir = relative_dir(dir, cwd, ws)?;
        return Ok(NewRequire {
            name: name.to_owned(),
            source: NewSource::Path { dir, copy: false },
        });
    }
    if let Some(url) = &args.git {
        if scope.is_some() || req.is_some() || args.scope.is_some() {
            return Err(usage(format!(
                "with `--git`, give a name only, as in `zan add {name} --git URL --rev REV`"
            )));
        }
        return Ok(NewRequire {
            name: name.to_owned(),
            source: NewSource::Git {
                url: url.clone(),
                rev: args.rev.clone(),
                sub_dir: None,
            },
        });
    }
    reservoir(text, scope, name, req, args)
}

/// The entry of a Reservoir package.
fn reservoir(
    text: &str,
    scope: Option<&str>,
    name: &str,
    req: Option<&str>,
    args: &AddArgs,
) -> Result<NewRequire, Error> {
    let pin = match (req, &args.rev) {
        (Some(_), Some(_)) => {
            return Err(usage(format!(
                "`{text}` has a version, so `--rev` does not apply"
            )));
        }
        (Some(range), None) => Pin::Version(range.to_owned()),
        (None, Some(rev)) => Pin::Rev(rev.clone()),
        (None, None) => Pin::None,
    };
    let (scope, name) = match (scope, &args.scope) {
        (Some(a), Some(b)) if a != b => {
            return Err(usage(format!(
                "the scope of `{text}` is `{a}`, but `--scope` gives `{b}`"
            )));
        }
        (Some(scope), _) => (scope.to_owned(), name.to_owned()),
        (None, Some(scope)) => (scope.clone(), name.to_owned()),
        (None, None) => {
            let (alias, scope) = alias(name).ok_or_else(|| Error::NoScope {
                name: name.to_owned(),
            })?;
            (scope.to_owned(), alias.to_owned())
        }
    };
    Ok(NewRequire {
        name,
        source: NewSource::Reservoir { scope, pin },
    })
}

/// The name and the scope of a known bare name. The case of the letters
/// does not count.
fn alias(name: &str) -> Option<(&'static str, &'static str)> {
    ALIASES
        .iter()
        .find(|(alias, _)| *alias == name)
        .or_else(|| {
            ALIASES
                .iter()
                .find(|(alias, _)| alias.eq_ignore_ascii_case(name))
        })
        .copied()
}

/// True if the text is a Git URL, such as `https://host/repo` or
/// `git@host:repo`.
fn is_url(text: &str) -> bool {
    text.contains("://") || text.starts_with("git@")
}

/// The package name in a URL: the last part, with no `.git`.
fn name_of_url(url: &str) -> Result<String, Error> {
    let path = url.trim_end_matches('/');
    let last = path.rsplit(['/', ':']).next().unwrap_or(path);
    let name = last.strip_suffix(".git").unwrap_or(last);
    if name.is_empty() || name.contains('@') {
        return Err(usage(format!(
            "zan cannot find a package name in `{url}`. Give one, as in `zan add NAME --git URL`"
        )));
    }
    Ok(name.to_owned())
}

/// The directory `dir`, which the user gave relative to `cwd`, as Lake
/// reads it: relative to the workspace `ws`, with `/` between parts.
fn relative_dir(dir: &Path, cwd: &Path, ws: &Path) -> Result<String, Error> {
    let given = cwd.join(dir);
    let target = fs::canonicalize(&given).map_err(|source| Error::Io {
        op: "find",
        path: given.clone(),
        source,
    })?;
    if !target.is_dir() {
        return Err(usage(format!("{} is not a directory", given.display())));
    }
    let base = fs::canonicalize(ws).map_err(|source| Error::Io {
        op: "find",
        path: ws.to_owned(),
        source,
    })?;
    let text = if let Some(rel) = relative(&base, &target) {
        rel.components()
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join("/")
    } else {
        let text = target.to_string_lossy();
        text.strip_prefix(r"\\?\")
            .unwrap_or(&text)
            .replace('\\', "/")
    };
    Ok(if text.is_empty() {
        ".".to_owned()
    } else {
        text
    })
}

/// The path from `base` to `target`. `None` if they have no common start,
/// as on two drives of Windows.
fn relative(base: &Path, target: &Path) -> Option<PathBuf> {
    let base: Vec<Component<'_>> = base.components().collect();
    let target: Vec<Component<'_>> = target.components().collect();
    let common = base.iter().zip(&target).take_while(|(a, b)| a == b).count();
    if common == 0 {
        return None;
    }
    let mut rel = PathBuf::new();
    for _ in common..base.len() {
        rel.push("..");
    }
    for part in &target[common..] {
        rel.push(part.as_os_str());
    }
    Some(rel)
}

/// A usage error.
fn usage(message: String) -> Error {
    Error::Usage { message }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(packages: &[&str]) -> AddArgs {
        AddArgs {
            packages: packages.iter().map(|p| (*p).to_owned()).collect(),
            git: None,
            rev: None,
            path: None,
            scope: None,
        }
    }

    fn one(args: &AddArgs) -> Result<NewRequire, Error> {
        let dir = Path::new(".");
        wishes(args, dir, dir).map(|mut w| w.remove(0))
    }

    fn reservoir_of(new: &NewRequire) -> (&str, &str, &Pin) {
        match &new.source {
            NewSource::Reservoir { scope, pin } => (&new.name, scope, pin),
            other => panic!("not Reservoir: {other:?}"),
        }
    }

    #[test]
    fn bare_names_take_the_scope_of_the_table() {
        let new = one(&args(&["batteries"])).unwrap();
        assert_eq!(
            reservoir_of(&new),
            ("batteries", "leanprover-community", &Pin::None)
        );
        let new = one(&args(&["qq@^1.2"])).unwrap();
        assert_eq!(
            reservoir_of(&new),
            (
                "Qq",
                "leanprover-community",
                &Pin::Version("^1.2".to_owned())
            )
        );
        let Err(Error::NoScope { name }) = one(&args(&["fermat"])) else {
            panic!("a name with no scope");
        };
        assert_eq!(name, "fermat");
    }

    #[test]
    fn a_scope_and_a_revision() {
        let mut a = args(&["acme/tools"]);
        a.rev = Some("v1".to_owned());
        let new = one(&a).unwrap();
        assert_eq!(
            reservoir_of(&new),
            ("tools", "acme", &Pin::Rev("v1".to_owned()))
        );
        a.scope = Some("other".to_owned());
        assert!(matches!(one(&a), Err(Error::Usage { .. })));
        let mut a = args(&["tools@1"]);
        a.rev = Some("v1".to_owned());
        assert!(matches!(one(&a), Err(Error::Usage { .. })));
    }

    #[test]
    fn a_url_gives_the_name() {
        let new = one(&args(&["https://github.com/acme/my-tools.git"])).unwrap();
        assert_eq!(new.name, "my-tools");
        assert!(matches!(
            new.source,
            NewSource::Git { ref url, rev: None, .. } if url == "https://github.com/acme/my-tools.git"
        ));
        let new = one(&args(&["git@github.com:acme/tools"])).unwrap();
        assert_eq!(new.name, "tools");
        assert!(matches!(
            one(&args(&["https://github.com/acme/.git"])),
            Err(Error::Usage { .. })
        ));
    }

    #[test]
    fn options_take_one_package() {
        let mut a = args(&["a", "b"]);
        a.git = Some("https://example.com/a".to_owned());
        assert!(matches!(
            wishes(&a, Path::new("."), Path::new(".")),
            Err(Error::Usage { .. })
        ));
        let mut a = args(&["acme/a"]);
        a.git = Some("https://example.com/a".to_owned());
        assert!(matches!(one(&a), Err(Error::Usage { .. })));
    }

    #[test]
    fn a_path_is_relative_to_the_workspace() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("ws");
        let lib = tmp.path().join("libs").join("tools");
        fs::create_dir_all(ws.join("sub")).unwrap();
        fs::create_dir_all(&lib).unwrap();
        let mut a = args(&["tools"]);
        a.path = Some(PathBuf::from("../../libs/tools"));
        let new = wishes(&a, &ws.join("sub"), &ws).unwrap().remove(0);
        assert_eq!(
            new.source,
            NewSource::Path {
                dir: "../libs/tools".to_owned(),
                copy: false
            }
        );
        a.path = Some(PathBuf::from("missing"));
        assert!(matches!(
            wishes(&a, &ws, &ws),
            Err(Error::Io { op: "find", .. })
        ));
    }
}
