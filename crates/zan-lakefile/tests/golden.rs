//! Compare the plans with the files that the real Lake wrote.
//!
//! The trees in `tests/golden` come from `lake new` and `lake init` of Lean
//! v4.36.0 (`~/.elan/toolchains/leanprover--lean4---v4.36.0/bin/lake`),
//! without `.git`. The math packages were made with `--offline`, so they
//! have no manifest. `lean-toolchain` is what Lake wrote with
//! `ELAN_TOOLCHAIN` set to the toolchain of the case, or with no
//! `ELAN_TOOLCHAIN` for `leanprover/lean4:v4.36.0`.

use std::collections::BTreeMap;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use zan_lakefile::{Lang, Options, PackageName, Template, plan};

const V4_36: &str = "leanprover/lean4:v4.36.0";

/// One run of Lake.
struct Case {
    /// The directory in `tests/golden`.
    golden: &'static str,
    /// The name that Lake got.
    name: &'static str,
    template: Template,
    lang: Lang,
    toolchain: &'static str,
    /// Files that existed before Lake ran.
    before: &'static [(&'static str, &'static str)],
}

const fn case(golden: &'static str, name: &'static str, template: Template, lang: Lang) -> Case {
    Case {
        golden,
        name,
        template,
        lang,
        toolchain: V4_36,
        before: &[],
    }
}

fn cases() -> Vec<Case> {
    use Lang::{Lean, Toml};
    use Template::{Exe, Lib, Math, MathLax, Std};
    let mut cases = Vec::new();
    for (template, dir) in [
        (Std, "std"),
        (Exe, "exe"),
        (Lib, "lib"),
        (MathLax, "math-lax"),
        (Math, "math"),
    ] {
        for (lang, ext) in [(Toml, "toml"), (Lean, "lean")] {
            let golden: &'static str = format!("new/{dir}-{ext}").leak();
            cases.push(case(golden, "hello", template, lang));
        }
    }
    cases.extend([
        case("names/my-pkg", "my-pkg", Lib, Toml),
        case("names/foo_bar", "foo_bar", Lib, Toml),
        case("names/Foo-Bar", "Foo.Bar", Lib, Toml),
        case("names/a b", "a b", Lib, Toml),
        case("names/fooBar", "fooBar", Lib, Toml),
        // `lake init` with no name takes the name of the directory.
        case("init/My-Proj", "My-Proj", Std, Toml),
        case("init/exe-in", "exe-in", Exe, Toml),
        case("init/twice", "twice", Std, Toml),
        case("init/named", "other-name", Math, Lean),
        case("init/escaped", "a b", Std, Lean),
        case("init/dots", "foo.bar.baz", Lib, Lean),
        Case {
            before: &[
                ("README.md", "# Mine\n"),
                (".gitignore", "*.olean\n"),
                ("Main.lean", "def main : IO Unit := pure ()\n"),
                ("Existing/Basic.lean", "-- mine\n"),
            ],
            ..case("init/existing", "existing", Std, Toml)
        },
        Case {
            before: &[("rootexists.lean", "-- root\n")],
            ..case("init/rootexists", "rootexists", Lib, Toml)
        },
        Case {
            toolchain: "v4.37.1",
            ..case("tc/bare", "bare", Lib, Toml)
        },
        Case {
            toolchain: "mytc",
            ..case("tc/linked", "linked", Lib, Toml)
        },
        Case {
            toolchain: "leanprover/lean4:nightly-2026-12-01",
            ..case("tc/nightly", "nightly", MathLax, Toml)
        },
        Case {
            toolchain: "leanprover/lean4:v4.38.0-rc2",
            ..case("tc/rc", "rc", Math, Toml)
        },
        case("tc/spaced", " spaced ", Lib, Toml),
    ]);
    cases
}

/// All files under `dir`, with their bytes, by relative path with `/`.
fn tree(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<String, Vec<u8>>) {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                walk(root, &path, out);
            } else {
                let rel = path.strip_prefix(root).unwrap();
                let rel = rel
                    .components()
                    .map(|c| c.as_os_str().to_string_lossy())
                    .collect::<Vec<_>>()
                    .join("/");
                out.insert(rel, fs::read(&path).unwrap());
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(dir, dir, &mut out);
    out
}

/// Write the plan of a case in `dir`, as `zan` does.
fn make(case: &Case, dir: &Path) {
    for (path, text) in case.before {
        let path = dir.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }
    let name = PackageName::parse(case.name).unwrap();
    let options = Options {
        name: &name,
        template: case.template,
        lang: case.lang,
        toolchain: case.toolchain,
        mathlib_rev: None,
    };
    let plan = plan(&options, |p| dir.join(p).exists());
    for file in &plan.files {
        let path = dir.join(&file.path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        if file.append {
            let mut f = fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&path)
                .unwrap();
            f.write_all(file.contents.as_bytes()).unwrap();
        } else {
            fs::write(&path, &file.contents).unwrap();
        }
    }
}

fn golden_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden")
}

#[test]
fn plans_match_the_files_of_lake() {
    let mut failed = Vec::new();
    let cases = cases();
    for case in &cases {
        let tmp = tempfile::tempdir().unwrap();
        make(case, tmp.path());
        let ours = tree(tmp.path());
        let lake = tree(&golden_dir().join(case.golden));
        if ours != lake {
            let keys = |t: &BTreeMap<String, Vec<u8>>| t.keys().cloned().collect::<Vec<_>>();
            let differ: Vec<&String> = ours
                .iter()
                .filter(|(k, v)| lake.get(*k).is_some_and(|l| l != *v))
                .map(|(k, _)| k)
                .collect();
            failed.push(format!(
                "{}: zan wrote {:?}, Lake wrote {:?}, different text in {differ:?}",
                case.golden,
                keys(&ours),
                keys(&lake)
            ));
        }
    }
    assert!(failed.is_empty(), "{}", failed.join("\n"));
}

#[test]
fn every_golden_tree_has_a_case() {
    let cases = cases();
    for group in ["new", "names", "init", "tc"] {
        for entry in fs::read_dir(golden_dir().join(group)).unwrap() {
            let name = format!("{group}/{}", entry.unwrap().file_name().to_string_lossy());
            assert!(cases.iter().any(|c| c.golden == name), "{name} has no case");
        }
    }
}
