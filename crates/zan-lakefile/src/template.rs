//! The templates of `lake new` and `lake init`.
//!
//! The text of each file is the text in `Lake/CLI/Init.lean` of Lean
//! v4.36.0 (Apache-2.0). Lake v4.35.0, v4.37.1 and v4.38.0-rc2 have the
//! same templates. [`plan`] follows `initPkg` of that file step by step.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use crate::name::{Name, PackageName, quote};
use crate::version::lean_version;

/// The configuration files that Lake reads, in the order that Lake looks
/// for them.
pub const CONFIG_FILES: [&str; 2] = ["lakefile.lean", "lakefile.toml"];

/// A template of `lake new`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Template {
    /// A library and an executable.
    Std,
    /// An executable.
    Exe,
    /// A library.
    Lib,
    /// A library that depends on Mathlib, with fewer options.
    MathLax,
    /// A library that depends on Mathlib, with the Mathlib options and the
    /// GitHub workflows of Mathlib projects.
    Math,
}

impl Template {
    /// The name of the template on the command line of Lake.
    pub fn name(self) -> &'static str {
        match self {
            Template::Std => "std",
            Template::Exe => "exe",
            Template::Lib => "lib",
            Template::MathLax => "math-lax",
            Template::Math => "math",
        }
    }

    /// True for the templates that depend on Mathlib.
    pub fn is_math(self) -> bool {
        matches!(self, Template::MathLax | Template::Math)
    }
}

/// The language of the configuration file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lang {
    /// `lakefile.toml`.
    Toml,
    /// `lakefile.lean`.
    Lean,
}

impl Lang {
    /// The name of the configuration file.
    pub fn config_file(self) -> &'static str {
        match self {
            Lang::Toml => "lakefile.toml",
            Lang::Lean => "lakefile.lean",
        }
    }

    /// The name of the language on the command line of Lake.
    pub fn name(self) -> &'static str {
        match self {
            Lang::Toml => "toml",
            Lang::Lean => "lean",
        }
    }
}

/// What to make.
#[derive(Debug, Clone, Copy)]
pub struct Options<'a> {
    /// The name of the package.
    pub name: &'a PackageName,
    /// The template.
    pub template: Template,
    /// The language of the configuration file.
    pub lang: Lang,
    /// The toolchain name to write in `lean-toolchain`, such as
    /// `leanprover/lean4:v4.36.0`. Lake also reads the Mathlib revision
    /// from it.
    pub toolchain: &'a str,
    /// The Mathlib revision to write in place of the revision that Lake
    /// takes from the toolchain. Lake has no option for this.
    pub mathlib_rev: Option<&'a str>,
}

/// A file to write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct File {
    /// The path, relative to the directory of the package.
    pub path: PathBuf,
    /// The text.
    pub contents: String,
    /// Add the text at the end of the file, and make the file if it does
    /// not exist. Otherwise, make the file or replace it.
    pub append: bool,
}

/// The files of a new package, in the order that Lake writes them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    /// The files to write.
    pub files: Vec<File>,
    /// The Mathlib revision in the configuration file, for a math template.
    pub mathlib_rev: Option<String>,
    /// True for a math template with a toolchain that is not a release.
    /// Lake then warns that Mathlib may not work.
    pub non_release: bool,
}

/// The files that `lake init` writes for `options` in a directory.
///
/// `exists` tells if a path, relative to the directory, exists now. Lake
/// does not replace a `README.md`, a `Main.lean`, a workflow or a
/// `Basic.lean` that exists. It uses the package name as the library name
/// if a module with that name exists.
///
/// The plan does not check for a configuration file. Lake stops when
/// `lakefile.<lang>` exists, so check [`CONFIG_FILES`] first.
///
/// The plan does not make a git repository. Lake runs `git init -q` after
/// `README.md`, if the directory is not in a git work tree.
pub fn plan(options: &Options<'_>, exists: impl Fn(&Path) -> bool) -> Plan {
    let mut planner = Planner {
        files: Vec::new(),
        written: HashSet::new(),
        exists,
    };
    let template = options.template;
    planner.workflows(template);

    // The library is the package name in upper camel case, unless a module
    // with the package name or the camel case name exists.
    let name = options.name.name();
    let (root, root_file) =
        if template == Template::Exe || planner.has(&name.module_file(Path::new(""))) {
            (name.clone(), None)
        } else {
            let root = name.upper_camel_case();
            let file = root.module_file(Path::new(""));
            if planner.has(&file) {
                (root, None)
            } else {
                (root, Some(file))
            }
        };

    let version = lean_version(options.toolchain);
    let rev = match options.mathlib_rev {
        Some(rev) => rev.to_owned(),
        None => version
            .as_deref()
            .map_or_else(|| "master".to_owned(), |v| format!("v{v}")),
    };
    planner.write(
        options.lang.config_file(),
        config(options.name, &root, template, options.lang, &rev),
    );

    if let Some(root_file) = root_file {
        // Lake takes the extension off the root file, so a part with a dot
        // stays whole.
        let mut basic = root_file.with_extension("");
        basic.push("Basic.lean");
        planner.write_new(basic, "def hello := \"world\"\n".to_owned());
        let contents = if template == Template::Math {
            format!("import {root}.Basic\n")
        } else {
            format!(
                "-- This module serves as the root of the `{root}` library.\n\
                 -- Import modules here that should be built as part of the library.\n\
                 import {root}.Basic\n"
            )
        };
        planner.write(root_file, contents);
    }
    let main = match template {
        Template::Std => Some(format!(
            "import {root}\n\ndef main : IO Unit :=\n  IO.println s!\"Hello, {{hello}}!\"\n"
        )),
        Template::Exe => Some(EXE_MAIN.to_owned()),
        _ => None,
    };
    if let Some(main) = main {
        planner.write_new("Main.lean", main);
    }
    let readme = if template == Template::Math {
        MATH_README.replace("{name}", &options.name.dotless())
    } else {
        format!("# {}", options.name.dotless())
    };
    planner.write_new("README.md", readme);

    planner.files.push(File {
        path: PathBuf::from(".gitignore"),
        contents: "/.lake\n".to_owned(),
        append: true,
    });
    if !options.toolchain.is_empty() {
        planner.write("lean-toolchain", format!("{}\n", options.toolchain));
    }
    Plan {
        files: planner.files,
        mathlib_rev: template.is_math().then_some(rev),
        non_release: template.is_math() && version.is_none(),
    }
}

/// The files of a plan, and the paths that the plan writes.
struct Planner<F> {
    files: Vec<File>,
    written: HashSet<PathBuf>,
    exists: F,
}

impl<F: Fn(&Path) -> bool> Planner<F> {
    /// True if the path exists, or an earlier step writes it.
    fn has(&self, path: &Path) -> bool {
        self.written.contains(path) || (self.exists)(path)
    }

    /// Write a file, and replace it if it exists.
    fn write(&mut self, path: impl Into<PathBuf>, contents: String) {
        let path = path.into();
        self.written.insert(path.clone());
        self.files.push(File {
            path,
            contents,
            append: false,
        });
    }

    /// Write a file if it does not exist. Return true if the plan writes it.
    fn write_new(&mut self, path: impl Into<PathBuf>, contents: String) -> bool {
        let path = path.into();
        if self.has(&path) {
            return false;
        }
        self.write(path, contents);
        true
    }

    /// `createLeanActionWorkflow` of Lake. It stops at the first workflow
    /// that exists.
    fn workflows(&mut self, template: Template) {
        let dir = Path::new(".github/workflows");
        let ci = if template == Template::Math {
            MATH_CI_WORKFLOW
        } else {
            CI_WORKFLOW
        };
        if !self.write_new(dir.join("lean_action_ci.yml"), ci.to_owned()) {
            return;
        }
        if template == Template::Math
            && self.write_new(dir.join("update.yml"), UPDATE_WORKFLOW.to_owned())
        {
            self.write_new(dir.join("create-release.yml"), RELEASE_WORKFLOW.to_owned());
        }
    }
}

/// The text of the configuration file.
fn config(name: &PackageName, root: &Name, template: Template, lang: Lang, rev: &str) -> String {
    let pkg = quote(&name.dotless());
    let exe = quote(&name.exe());
    let rev = quote(rev);
    match lang {
        Lang::Toml => {
            let lib = quote(&root.to_string());
            match template {
                Template::Std => format!(
                    "name = {pkg}\nversion = \"0.1.0\"\ndefaultTargets = [{exe}]\n\n\
                     [[lean_lib]]\nname = {lib}\n\n\
                     [[lean_exe]]\nname = {exe}\nroot = \"Main\"\n"
                ),
                Template::Exe => format!(
                    "name = {pkg}\nversion = \"0.1.0\"\ndefaultTargets = [{exe}]\n\n\
                     [[lean_exe]]\nname = {exe}\nroot = \"Main\"\n"
                ),
                Template::Lib => format!(
                    "name = {pkg}\nversion = \"0.1.0\"\ndefaultTargets = [{lib}]\n\n\
                     [[lean_lib]]\nname = {lib}\n"
                ),
                Template::MathLax => format!(
                    "name = {pkg}\nversion = \"0.1.0\"\nkeywords = [\"math\"]\n\
                     defaultTargets = [{lib}]\n\n\
                     [leanOptions]\n\
                     pp.unicode.fun = true # pretty-prints `fun a \u{21a6} b`\n\n\
                     [[require]]\nname = \"mathlib\"\nscope = \"leanprover-community\"\n\
                     rev = {rev}\n\n\
                     [[lean_lib]]\nname = {lib}\n"
                ),
                Template::Math => format!(
                    "name = {pkg}\nversion = \"0.1.0\"\nkeywords = [\"math\"]\n\
                     defaultTargets = [{lib}]\n\n\
                     [leanOptions]\n\
                     pp.unicode.fun = true # pretty-prints `fun a \u{21a6} b`\n\
                     relaxedAutoImplicit = false\n\
                     weak.linter.mathlibStandardSet = true\n\
                     maxSynthPendingDepth = 3\n\n\
                     [[require]]\nname = \"mathlib\"\nscope = \"leanprover-community\"\n\
                     rev = {rev}\n\n\
                     [[lean_lib]]\nname = {lib}\n"
                ),
            }
        }
        Lang::Lean => {
            let lib = root.escape_all();
            let head = format!(
                "import Lake\nopen Lake DSL\n\npackage {pkg} where\n  version := v!\"0.1.0\"\n"
            );
            match template {
                Template::Std => format!(
                    "{head}\nlean_lib {lib} where\n  -- add library configuration options here\n\n\
                     @[default_target]\nlean_exe {exe} where\n  root := `Main\n"
                ),
                Template::Exe => {
                    format!("{head}\n@[default_target]\nlean_exe {exe} where\n  root := `Main\n")
                }
                Template::Lib => format!(
                    "{head}\n@[default_target]\nlean_lib {lib} where\n  \
                     -- add library configuration options here\n"
                ),
                Template::MathLax => format!(
                    "{head}  keywords := #[\"math\"]\n  leanOptions := #[\n    \
                     \u{27e8}`pp.unicode.fun, true\u{27e9} -- pretty-prints `fun a \u{21a6} b`\n  \
                     ]\n\n{MATHLIB_REQUIRE} @ git {rev}\n\n\
                     @[default_target]\nlean_lib {lib} where\n  \
                     -- add any library configuration options here\n"
                ),
                Template::Math => format!(
                    "{head}  keywords := #[\"math\"]\n  leanOptions := #[\n    \
                     \u{27e8}`pp.unicode.fun, true\u{27e9}, -- pretty-prints `fun a \u{21a6} b`\n    \
                     \u{27e8}`relaxedAutoImplicit, false\u{27e9},\n    \
                     \u{27e8}`maxSynthPendingDepth, .ofNat 3\u{27e9},\n    \
                     \u{27e8}`weak.linter.mathlibStandardSet, true\u{27e9},\n  \
                     ]\n\n{MATHLIB_REQUIRE} @ git {rev}\n\n\
                     @[default_target]\nlean_lib {lib} where\n  \
                     -- add any library configuration options here\n"
                ),
            }
        }
    }
}

/// The start of the `require` line for Mathlib in `lakefile.lean`.
const MATHLIB_REQUIRE: &str = "require \"leanprover-community\" / \"mathlib\"";

/// `Main.lean` of the `exe` template.
const EXE_MAIN: &str = "def main : IO Unit :=\n  IO.println s!\"Hello, world!\"\n";

/// `README.md` of the `math` template. `{name}` is the package name.
const MATH_README: &str = "# {name}

## GitHub configuration

To set up your new GitHub repository, follow these steps:

* Under your repository name, click **Settings**.
* In the **Actions** section of the sidebar, click \"General\".
* Check the box **Allow GitHub Actions to create and approve pull requests**.
* Click the **Pages** section of the settings sidebar.
* In the **Source** dropdown menu, select \"GitHub Actions\".

After following the steps above, you can remove this section from the README file.
";

/// The CI workflow of most templates.
const CI_WORKFLOW: &str = "name: Lean Action CI

on:
  push:
  pull_request:
  workflow_dispatch:

jobs:
  build:
    runs-on: ubuntu-latest

    steps:
      - uses: actions/checkout@v7
      - uses: leanprover/lean-action@v1
";

/// The CI workflow of the `math` template, which also builds the docs.
const MATH_CI_WORKFLOW: &str = "name: Lean Action CI

on:
  push:
  pull_request:
  workflow_dispatch:

# Sets permissions of the GITHUB_TOKEN to allow deployment to GitHub Pages
permissions:
  contents: read # Read access to repository contents
  pages: write # Write access to GitHub Pages
  id-token: write # Write access to ID tokens

jobs:
  build:
    runs-on: ubuntu-latest

    steps:
      - uses: actions/checkout@v7
      - uses: leanprover/lean-action@v1
      - uses: leanprover-community/docgen-action@v1
";

/// The workflow of the `math` template that updates Mathlib.
const UPDATE_WORKFLOW: &str = "name: Update Dependencies

on:
  # schedule:             # Sets a schedule to trigger the workflow
  #   - cron: \"0 8 * * *\" # Every day at 08:00 AM UTC (see https://docs.github.com/en/actions/writing-workflows/choosing-when-your-workflow-runs/events-that-trigger-workflows#schedule)
  workflow_dispatch:    # Allows the workflow to be triggered manually via the GitHub interface

jobs:
  check-for-updates: # Determines which updates to apply.
    runs-on: ubuntu-latest
    outputs:
      is-update-available: ${{ steps.check-for-updates.outputs.is-update-available }}
      new-tags: ${{ steps.check-for-updates.outputs.new-tags }}
    steps:
      - name: Run the action
        id: check-for-updates
        uses: leanprover-community/mathlib-update-action@v1
        # START CONFIGURATION BLOCK 1
        # END CONFIGURATION BLOCK 1
  do-update: # Runs the upgrade, tests it, and makes a PR/issue/commit.
    runs-on: ubuntu-latest
    permissions:
      contents: write      # Grants permission to push changes to the repository
      issues: write        # Grants permission to create or update issues
      pull-requests: write # Grants permission to create or update pull requests
    needs: check-for-updates
    if: ${{ needs.check-for-updates.outputs.is-update-available == 'true' }}
    strategy: # Runs for each update discovered by the `check-for-updates` job.
      max-parallel: 1 # Ensures that the PRs/issues are created in order.
      matrix:
        tag: ${{ fromJSON(needs.check-for-updates.outputs.new-tags) }}
    steps:
      - name: Run the action
        id: update-the-repo
        uses: leanprover-community/mathlib-update-action/do-update@v1
        with:
          tag: ${{ matrix.tag }}
          # START CONFIGURATION BLOCK 2
          on_update_succeeds: pr # Create a pull request if the update succeeds
          on_update_fails: issue # Create an issue if the update fails
          # END CONFIGURATION BLOCK 2
";

/// The workflow of the `math` template that tags a new toolchain.
const RELEASE_WORKFLOW: &str = "name: Create Release

on:
  push:
    branches:
      - 'main'
      - 'master'
    paths:
      - 'lean-toolchain'

jobs:
  lean-release-tag:
    name: Add Lean release tag
    runs-on: ubuntu-latest
    permissions:
      contents: write
    steps:
    - name: lean-release-tag action
      uses: leanprover-community/lean-release-tag@v1
      with:
        do-release: true
        GITHUB_TOKEN: ${{ secrets.GITHUB_TOKEN }}
";

#[cfg(test)]
mod tests {
    use super::*;

    fn options(name: &PackageName, template: Template, lang: Lang) -> Options<'_> {
        Options {
            name,
            template,
            lang,
            toolchain: "leanprover/lean4:v4.36.0",
            mathlib_rev: None,
        }
    }

    fn paths(plan: &Plan) -> Vec<String> {
        plan.files
            .iter()
            .map(|f| f.path.to_string_lossy().replace('\\', "/"))
            .collect()
    }

    #[test]
    fn the_math_rev_follows_the_toolchain() {
        let name = PackageName::parse("hello").unwrap();
        let mut o = options(&name, Template::Math, Lang::Toml);
        assert_eq!(plan(&o, |_| false).mathlib_rev.as_deref(), Some("v4.36.0"));
        o.toolchain = "leanprover/lean4:nightly-2026-12-01";
        let p = plan(&o, |_| false);
        assert_eq!(p.mathlib_rev.as_deref(), Some("master"));
        assert!(p.non_release);
        o.mathlib_rev = Some("abc123");
        let p = plan(&o, |_| false);
        assert_eq!(p.mathlib_rev.as_deref(), Some("abc123"));
        assert!(p.files[3].contents.contains("rev = \"abc123\""));
        assert_eq!(
            plan(&options(&name, Template::Std, Lang::Toml), |_| false).mathlib_rev,
            None
        );
    }

    #[test]
    fn workflows_stop_at_the_first_that_exists() {
        let name = PackageName::parse("hello").unwrap();
        let o = options(&name, Template::Math, Lang::Toml);
        let p = plan(&o, |p| p.ends_with("update.yml"));
        let paths = paths(&p);
        assert!(paths.contains(&".github/workflows/lean_action_ci.yml".to_owned()));
        assert!(!paths.iter().any(|p| p.ends_with("create-release.yml")));
        let p = plan(&o, |p| p.ends_with("lean_action_ci.yml"));
        assert!(!p.files.iter().any(|f| f.path.starts_with(".github")));
    }

    #[test]
    fn a_root_that_is_main_is_written_once() {
        // `main_` is not reserved, but its library is `Main`, so the root
        // module is `Main.lean` and Lake does not write the main file.
        let name = PackageName::parse("main_").unwrap();
        let p = plan(&options(&name, Template::Std, Lang::Toml), |_| false);
        let main: Vec<&File> = p
            .files
            .iter()
            .filter(|f| f.path == Path::new("Main.lean"))
            .collect();
        assert_eq!(main.len(), 1);
        assert!(main[0].contents.starts_with("-- This module"));
    }

    #[test]
    fn an_empty_toolchain_writes_no_toolchain_file() {
        let name = PackageName::parse("hello").unwrap();
        let mut o = options(&name, Template::Lib, Lang::Lean);
        o.toolchain = "";
        let p = plan(&o, |_| false);
        assert!(!paths(&p).contains(&"lean-toolchain".to_owned()));
    }
}
