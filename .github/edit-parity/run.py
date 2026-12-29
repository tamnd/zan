"""Compare `zan plan` with Lake after random edits of a real project.

Usage: python3 -I -X utf8 run.py CORPUS --first N --count N --zan ZAN --work DIR
       --out DIR --lean TAG --second TAG [--batteries TAG] [--edits LIST]

CORPUS is `multi` (a project with five packages: the root, two Git
dependencies, one of them with a lakefile.lean, and a path dependency),
`native` (the same project, with static libraries as targets and more edits
of what Lake compiles from C), `exe` (as `native`, with two executables as
targets and more edits of them), `gate` (as `multi`, but the Git dependencies
have the names `mathlib` and `batteries`, so that the build gate checks the
project) or `batteries` (the repository of Batteries).

The script makes the project in DIR and builds it with the real Lake of the
toolchain, not with the proxy of zan. Then it runs COUNT edit scripts. Script
N is a series of 1 to 6 random edits, and the seed N gives all of it. Each
script starts from a copy of the built project at the same path, so one script
can run alone: give `--first N --count 1`. `--edits 0,2` runs only some edits
of it.

After the edits of a script:

1. `zan plan` says what Lake would do with each module.
2. `lake build --no-build -v` runs on a copy. Lake stops at the first module
   of each chain that is not up to date.
3. `lake build -v` runs. Its job lines say which modules Lake built.
4. `zan plan` runs again, and `lake build --no-build -v` too. So the state
   after the build, also after a build that failed, is a second check.

The script compares the plan with each run of Lake, module by module:

- MISSED: zan says "up to date" or "restore", and Lake builds the module.
  This is the worst fault.
- EXTRA: zan says "build", and Lake does not build the module.
- FALSE STOP: the corpus `gate` builds with `ZAN_BUILD_GATE=1` and the `lake`
  proxy of zan. The gate stopped the build with Z0201, but the real Lake then
  builds no module of `mathlib` or `batteries`. If the real Lake fails, this is
  not a difference, and the script counts it apart.
- NO STOP: Lake builds a module of `mathlib` or `batteries`, and the gate did
  not stop and did not say that it cannot tell.
- OTHER: another difference, such as a module that is not in the plan.
- NOT IDLE: `zan build` says "Up to date" and starts no Lake, but the real
  `lake build` then does something, shows a message, fails or changes a file
  other than a `.hash` file.
  The script runs `zan build` after the build, and before it if the plan says
  that all is up to date.
- INDEX: the plan with the trace index (ZAN_TRACE_INDEX=1) is not the plan
  without it. The index comes from the base project and from each `lake
  build` in the script, so it is older than the edits after them.
- "May build", "mismatch", "unknown" and a plan that fails are not a
  difference: zan says that it cannot tell. The script counts them by reason.
- "May build" is right only if an import of the module is not up to date. If
  Lake built no import of it, that is a difference (OTHER).
- The object files, the static libraries and the executables of the plan have
  the same checks. A job of Lake for such a file that is not in the plan is MISSED too.
- The project as a whole has one more decision: does zan say "nothing to
  build" exactly when `lake build --no-build` finds nothing to build?
- When a build fails, Lake can stop before it asks for a module that zan
  says is up to date, such as in a build cycle through `needs`. Then Lake has
  no decision to compare. The script counts these modules apart.
- Lake labels a file that it restores from its artifact cache "Replayed". The
  script counts it as a restore only if the log of that job names exactly the
  file that the plan names.
- After Lake took a module from its artifact cache with no trace, it labels
  the module "Reused" in each later run, also when there is nothing to do. The
  script counts "Reused" as work only if a build file of the module is new,
  gone or changed after the run.
- A module of a target with `needs` ends with "Ran" when a needed target
  fails. For `lake build --no-build` this is not a difference only if a job of
  the needed target failed in the same log, and the real build then builds the
  module and reaches its executable. A plain "Ran" stays a difference.
- With `precompileModules`, a module waits for the shared library of each
  other library that it imports. If a module of that library fails, Lake
  never starts the importer. This is not a difference only if the job of the
  shared library ended with "Ran" and a module of it failed in the same log.
  A module that nothing imports can be in the plan only for the shared library
  of its library. If the importer that asks for that library is in a build
  cycle, or fails at the import of a module of the cycle, the log has no line
  for the module or the shared library.
- If zan says that it does not plan the root module of an executable, the
  modules that this root imports can be missing from the plan too.
- `run.py --self-test` checks these rules on short logs, also the cases
  where the difference must stay.

The script runs on Linux, macOS and Windows. On Windows the clones have CRLF
if the Git of the system says so, as for a user.

For a script with a difference, the script removes edits one at a time while
the difference stays, and prints the shortest script. The exit status is 1 if
there is a difference.
"""

import argparse
import collections
import hashlib
import json
import os
import pathlib
import random
import re
import shutil
import stat
import subprocess
import sys
import time

IMPORT = re.compile(r"^((?:public |private |meta )*)import (all )?([\w.«»']+)[ \t]*(?:--[^\r\n]*)?(?=\r?$)", re.MULTILINE)
# The `module` keyword after the first comments.
HEADER = re.compile(r"\A((?:\s+|--[^\n]*\n|/-(?!-|!).*?-/)*)module\b[ \t]*\r?\n", re.DOTALL)
JOB = re.compile(r"\S \[\d+/\d+\] (?:\(Optional\) )?(\S+) (\S+)(.*)")
START = re.compile(r"\A(?:\s+|--[^\n]*\n|/-(?!-|!).*?-/)*", re.DOTALL)
BUILT = ("Built", "Building")
FRESH = ("Replayed", "Replaying")
# A job that Lake labels "Replayed" and that restored its file from the
# artifact cache (`buildArtifactUnlessUpToDate` in Lake's
# `Build/Common.lean`: `replayCachedIfUpToDate`, then `restoreArtifact`).
# `file_jobs` gives this verb only if the log of the job names its own file.
REPLAYED_RESTORED = "Replayed, restored"
RESTORED = ("Unpacked", "Unpacking", "Reused", "Reusing", REPLAYED_RESTORED)
# The job ended before Lake looked at the module, because an import failed.
STOPPED = ("Ran", "Running")
NO_BUILD = "needs to be rebuilt"
WINDOWS = os.name == "nt"
# An argument of the linker that works. The clang of Lean for macOS has no libm.
LINK_ARG = "-L/usr/lib" if sys.platform == "darwin" else "-lm"


def run(cmd, cwd, env=None, check=True, timeout=1800):
    p = subprocess.run(
        [str(c) for c in cmd], cwd=cwd, env=env, timeout=timeout, check=False,
        stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
    )
    text = p.stdout.decode("utf-8", "replace")
    if check and p.returncode != 0:
        sys.exit(f"{' '.join(map(str, cmd))} in {cwd} failed with {p.returncode}:\n{text[-4000:]}")
    return p.returncode, text


def put(path, text):
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_bytes(text.encode())


def change(path, data):
    """New bytes for a build file. Lake makes the files that it shares with
    its artifact cache read-only, so this makes a new file."""
    if path.exists():
        delete(path)
    path.write_bytes(data)


def delete(path):
    """Remove a file. Windows does not remove a file that is read-only."""
    if WINDOWS:
        path.chmod(stat.S_IWRITE)
    path.unlink()


def delete_dir(path):
    """Remove a directory, if it is there. Git and Lake have read-only files."""
    def again(function, name, _):
        os.chmod(name, stat.S_IWRITE)
        function(name)

    if path.exists():
        if WINDOWS:
            shutil.rmtree(path, onexc=again)
        else:
            shutil.rmtree(path)


def copy(src, dst):
    """Copy a directory with the times of its files."""
    if WINDOWS:
        shutil.copytree(src, dst, symlinks=True)
    else:
        clone = "-c" if sys.platform == "darwin" else "--reflink=auto"
        subprocess.run(["cp", "-a", clone, str(src), str(dst)], check=True)


def move(src, dst):
    """Rename a directory. On Windows a scanner can still have a file open."""
    for wait in (1, 2, 4, 8, 0):
        try:
            os.rename(src, dst)
            return
        except PermissionError:
            if not WINDOWS or not wait:
                raise
            time.sleep(wait)


# ---------------------------------------------------------------- projects

DEPB = {
    "lakefile.lean": """import Lake
open Lake DSL

package depb where
  leanOptions := #[⟨`autoImplicit, false⟩]

@[default_target]
lean_lib DepB
""",
    "DepB.lean": "import DepB.Core\nimport DepB.Mod\n",
    "DepB/Core.lean": "def DepB.core : Nat := 3\n",
    "DepB/Mod.lean": "module\npublic section\ndef DepB.mod : Nat := 4\n",
}
DEPA = {
    "lakefile.toml": """name = "depa"
defaultTargets = ["DepA"]

[[require]]
name = "depb"
git = "@REMOTES@/depb"
rev = "main"

[[lean_lib]]
name = "DepA"
""",
    "DepA.lean": "import DepA.Basic\nimport DepA.Mod\n",
    "DepA/Basic.lean": "import DepB.Core\ndef DepA.basic : Nat := DepB.core + 1\n",
    "DepA/Mod.lean": "module\npublic import DepB.Mod\npublic section\ndef DepA.mod : Nat := DepB.mod + 1\n",
    "DepA/Tool.lean": "import DepA.Basic\ndef DepA.tool : Nat := DepA.basic\n",
}
MULTI = {
    "lakefile.toml": """name = "multi"
version = "0.1.0"
defaultTargets = ["Multi", "Extra"]
leanOptions = {pp.unicode.fun = true}

[[require]]
name = "depa"
git = "@REMOTES@/depa"
rev = "main"

[[require]]
name = "depc"
path = "depc"

[[lean_lib]]
name = "Multi"

[[lean_lib]]
name = "Extra"
globs = ["Extra.+"]

[[lean_lib]]
name = "Loose"

[[lean_exe]]
name = "tool"
root = "Main"
""",
    "Multi.lean": "import Multi.Top\nimport Multi.Leaf\nimport Multi.Mod.D\nimport Multi.Warn\nimport Multi.Crlf\n",
    "Multi/Basic.lean": "import DepC\ndef Multi.one : Nat := 1\ntheorem Multi.one_pos : 0 < Multi.one := by decide\n",
    "Multi/Leaf.lean": 'def Multi.leaf : String := "leaf"\n',
    "Multi/List.lean": """import Multi.Basic
def Multi.ones (n : Nat) : List Nat := List.replicate n Multi.one
theorem Multi.ones_length (n : Nat) : (Multi.ones n).length = n := by simp [Multi.ones]
""",
    "Multi/Meta.lean": 'import Lean\nopen Lean Elab Command\nelab "#multi" : command => logInfo "multi"\n',
    "Multi/Sum.lean": """import Multi.List
import Multi.Meta
import DepA.Basic
def Multi.sum (n : Nat) : Nat := (Multi.ones n).foldl (· + ·) DepA.basic
#multi
""",
    "Multi/Top.lean": "import Multi.Sum\nimport Multi.List\ntheorem Multi.top : Multi.sum 0 = DepA.basic := rfl\n",
    "Multi/Warn.lean": "import Multi.Leaf\ntheorem Multi.warn : Multi.leaf = Multi.leaf ++ \"\" := by sorry\n",
    "Multi/Crlf.lean": "import Multi.Leaf\r\ndef Multi.crlf : Nat := 7\r\n",
    "Multi/Mod/A.lean": "module\npublic section\ndef Multi.Mod.a : Nat := 1\n",
    "Multi/Mod/B.lean": """module
public import Multi.Mod.A
import DepA.Mod
public section
def Multi.Mod.b : Nat := Multi.Mod.a + 1
""",
    "Multi/Mod/C.lean": """module
import Multi.Mod.B
import all Multi.Mod.A
public section
def Multi.Mod.c : Nat := 2
""",
    "Multi/Mod/E.lean": """module
public meta import Multi.Mod.A
public section
meta def Multi.Mod.e : Nat := Multi.Mod.a
""",
    "Multi/Mod/D.lean": "import Multi.Mod.C\nimport Multi.Mod.E\ndef Multi.Mod.d : Nat := Multi.Mod.c\n",
    "Extra/One.lean": "import Multi.Basic\ndef Extra.one : Nat := Multi.one\n",
    "Extra/Two.lean": "import Extra.One\nimport DepA\ndef Extra.two : Nat := Extra.one + DepA.basic\n",
    "Extra/Sub/Three.lean": "import Multi.Leaf\ndef Extra.three : String := Multi.leaf\n",
    "Loose.lean": "import Multi.List\nimport DepA.Tool\ndef Loose.x : Nat := DepA.tool\n",
    "Main.lean": "import Multi.Leaf\ndef main : IO Unit := IO.println Multi.leaf\n",
    "depc/lakefile.toml": 'name = "depc"\ndefaultTargets = ["DepC"]\n\n[[lean_lib]]\nname = "DepC"\n',
    "depc/DepC.lean": "import DepC.X\n",
    "depc/DepC/X.lean": "def DepC.x : Nat := 5\n",
}

# The names of the Git dependencies in the corpus `gate`. The build gate of zan
# checks a project with a package `mathlib`, and there the modules of its Git
# dependencies whose root is in the Mathlib cache.
GATED = {"DepA": "Mathlib", "DepB": "Batteries", "depa": "mathlib", "depb": "batteries"}

# The second executable of the corpus `exe`. It links modules of all packages,
# and one of a library that no other module uses.
EXE = {
    "App.lean": "import App.Own\nimport Multi.List\nimport DepA.Tool\n"
                "def main : IO Unit := IO.println s!\"{App.own + DepA.tool}\"\n",
    "App/Own.lean": "import Extra.One\ndef App.own : Nat := Extra.one\n",
}
EXE_TOML = """
[[lean_lib]]
name = "Own"
roots = ["App.Own"]

[[lean_exe]]
name = "app"
root = "App"
supportInterpreter = true
moreLinkArgs = ["@LINK_ARG@"]
"""


class World:
    """The directories, the toolchains and the commands."""

    def __init__(self, args):
        self.args = args
        self.gate = args.corpus == "gate"
        self.top = pathlib.Path(args.work).resolve()
        self.live = self.top / "live"  # the project and Lake's cache of a script
        self.project = self.live / "project"
        self.base = self.top / "base"
        self.remotes = self.top / "remotes"
        self.zan = pathlib.Path(args.zan).resolve()
        self.tags = [args.lean, args.second]
        self.homes = {}
        for tag in self.tags:
            at = self.top / f"tc-{tag}"
            put(at / "lean-toolchain", f"leanprover/lean4:{tag}\n")
            run([self.zan, "toolchain", "install", f"leanprover/lean4:{tag}"], at)
            _, out = run([self.zan, "toolchain", "which", "lake"], at)
            lake = pathlib.Path(out.strip().splitlines()[-1])
            if not lake.is_file():
                sys.exit(f"no lake for {tag}: {out}")
            self.homes[tag] = lake
        self.revs = {}
        if self.gate:
            self.proxy = self.top / "bin" / ("lake.exe" if WINDOWS else "lake")
            self.proxy.parent.mkdir(parents=True, exist_ok=True)
            shutil.copy2(self.zan, self.proxy)

    def named(self, text):
        """`text` with the names of the dependencies in this corpus."""
        for old, new in GATED.items() if self.gate else ():
            text = text.replace(old, new)
        return text

    def env(self, cache):
        env = {k: v for k, v in os.environ.items() if not k.startswith(("LAKE", "LEAN", "ELAN", "ZAN_PLAN", "ZAN_TRACE", "ZAN_BUILD_GATE", "ZAN_ALLOW_BUILD"))}
        env["LAKE_CACHE_DIR"] = str(self.live / "lake-cache")
        env["GIT_CONFIG_GLOBAL"] = str(self.top / "gitconfig")
        if cache is not None:
            env["LAKE_ARTIFACT_CACHE"] = cache
        return env

    def tag(self):
        text = (self.project / "lean-toolchain").read_text().strip()
        return text.removeprefix("leanprover/lean4:")

    def lake(self, cache, *args):
        """Run the real Lake that `lean-toolchain` asks for."""
        env = self.env(cache)
        env["ELAN_TOOLCHAIN"] = f"leanprover/lean4:{self.tag()}"
        return run([self.homes[self.tag()], *args], self.project, env, check=False)

    def gated(self, cache, *args):
        """Run Lake through the proxy of zan, with the build gate."""
        env = self.env(cache)
        env["ZAN_BUILD_GATE"] = "1"
        return run([self.proxy, *args], self.project, env, check=False)

    def build(self, cache, *targets):
        """Run `zan build`, without `-v`."""
        return run([self.zan, "build", *targets], self.project, self.env(cache), check=False)

    def plan(self, cache, targets, index=False):
        """The plan, or the error text. With `index`, zan reads and writes
        the trace index of the project."""
        env = self.env(cache)
        env["ZAN_TRACE_INDEX"] = "1" if index else "0"
        code, out = run([self.zan, "--json", "plan", *targets], self.project, env, check=False)
        for line in out.splitlines():
            try:
                event = json.loads(line)
            except ValueError:
                continue
            if isinstance(event, dict) and event.get("type") == "result" and event.get("data"):
                plan = event["data"]
                # Exit code 1 says that Lake changes a package first.
                want = 1 if any(e.get("kind") == "checkout" for e in plan["unknown"]) else 0
                if code != want or event.get("exit_code") != want:
                    sys.exit(f"zan plan exited with {code}, not {want}:\n{out[-4000:]}")
                return plan, out
        if code == 0:
            sys.exit(f"zan plan gives no result and exits with 0:\n{out[-4000:]}")
        return None, out

    def make(self):
        delete_dir(self.live)
        self.project.mkdir(parents=True)
        put(self.top / "gitconfig", "[user]\n name = test\n email = test@example.com\n[protocol \"file\"]\n allow = always\n[advice]\n detachedHead = false\n")
        if self.args.corpus != "batteries":
            self.make_multi()
            targets = ["Multi", "Extra", "Loose", "tool"]
            if self.args.corpus == "native":
                targets += ["Multi:static", "Extra:static", "depa/DepA:static"]
            elif self.args.corpus == "exe":
                targets += ["app"]
        else:
            run(["git", "clone", "-q", "--depth", "1", "--branch", self.args.batteries,
                 "https://github.com/leanprover-community/batteries", self.project], self.top)
            put(self.project / "lean-toolchain", f"leanprover/lean4:{self.args.lean}\n")
            targets = ["Batteries", "BatteriesTest", "runLinter"]
        code, out = self.lake(None, "build", *targets)
        print(out[-1500:])
        if code != 0:
            sys.exit("the first build failed")
        plan, out = self.plan(None, targets, index=True)
        if plan is None:
            sys.exit(f"zan has no plan after the first build:\n{out[-4000:]}")
        # zan has the trace index only on Unix.
        if os.name == "posix" and not (self.project / ".lake/zan-trace-index").exists():
            sys.exit("zan plan made no trace index")
        delete_dir(self.base)
        copy(self.live, self.base)

    def make_multi(self):
        env = self.env(None)

        def git(at, *args):
            return run(["git", *args], at, env)[1].strip()

        for name, files in (("depb", DEPB), ("depa", DEPA)):
            mod = self.named("DepA" if name == "depa" else "DepB")
            first = "Basic" if name == "depa" else "Core"
            name = self.named(name)
            at = self.remotes / name
            delete_dir(at)
            at.mkdir(parents=True)
            git(at, "init", "-q", "-b", "main")
            put(at / ".gitignore", "/.lake\n")
            put(at / "lean-toolchain", f"leanprover/lean4:{self.args.lean}\n")
            for file, text in files.items():
                put(at / self.named(file), self.named(text).replace("@REMOTES@", self.remotes.as_uri()))
            if self.gate and name == "mathlib":
                # The gate reads the packages of the Mathlib cache in the
                # manifest of Mathlib.
                put(at / "lake-manifest.json", json.dumps({
                    "version": "1.2.0", "packagesDir": ".lake/packages", "name": "mathlib", "lakeDir": ".lake",
                    "packages": [{
                        "url": (self.remotes / "batteries").as_uri(), "type": "git", "subDir": None, "scope": "",
                        "rev": self.revs["batteries"][0], "name": "batteries", "manifestFile": "lake-manifest.json",
                        "inputRev": "main", "inherited": False, "configFile": "lakefile.lean"}]}, indent=1) + "\n")
            commits = []

            def commit(what, at=at, commits=commits):
                git(at, "add", "-A")
                git(at, "commit", "-q", "--allow-empty", "-m", what)
                commits.append(git(at, "rev-parse", "HEAD"))

            commit("first")
            src = at / mod / f"{first}.lean"
            put(src, src.read_text() + f"theorem {mod}.more : True := trivial\n")
            commit("a new theorem")
            put(at / "README.md", "no change of a module\n")
            commit("a file that is not a module")
            put(at / mod / "New.lean", f"import {mod}.{first}\ndef {mod}.new : Nat := 9\n")
            put(at / f"{mod}.lean", (at / f"{mod}.lean").read_text() + f"import {mod}.New\n")
            commit("a new module")
            git(at, "checkout", "-q", "--detach", commits[0])
            git(at, "branch", "-f", "main", commits[0])
            for i, rev in enumerate(commits):
                git(at, "tag", f"t{i}", rev)
            self.revs[name] = commits
        for file, text in MULTI.items():
            put(self.project / file, self.named(text).replace("@REMOTES@", self.remotes.as_uri()))
        if self.args.corpus == "exe":
            for file, text in EXE.items():
                put(self.project / file, text)
            path = self.project / "lakefile.toml"
            put(path, ensure_newline(read(path)) + EXE_TOML.replace("@LINK_ARG@", LINK_ARG))
        put(self.project / "lean-toolchain", f"leanprover/lean4:{self.args.lean}\n")
        code, out = self.lake(None, "update")
        if code != 0:
            sys.exit(f"lake update failed:\n{out}")

    def reset(self):
        delete_dir(self.live)
        copy(self.base, self.live)

    def as_from_cache(self):
        """Make the build files of the Git dependencies look as after
        `zan cache get`: the traces have no inputs and no log, and zan has
        the record of the get."""
        for name in ("mathlib", "batteries"):
            for path in sorted((self.project / ".lake/packages" / name / ".lake/build/lib").rglob("*.trace")):
                trace = json.loads(read(path))
                if "depHash" in trace:
                    put(path, json.dumps(trace | {"inputs": [], "log": []}))
        put(self.project / ".lake/zan/cache-get-v2.json", json.dumps({
            "rev": self.revs["mathlib"][0], "toolchain": f"leanprover/lean4:{self.args.lean}",
            "missing": 0, "needed": False}) + "\n")


# ------------------------------------------------------------------- edits


class Skip(Exception):
    """The edit does not fit this project or this state."""


# How often each kind of edit comes.
KINDS = {
    "body": 22, "comment": 7, "error": 2, "import_add": 9, "import_remove": 6, "module_add": 6,
    "module_rename": 4, "module_delete": 4, "header": 6, "touch": 3, "option": 12, "lean_config": 3,
    "toolchain": 7, "manifest": 5, "checkout": 5, "artifact": 8, "trace": 8, "hash": 6,
    "files_gone": 4, "old_build": 2, "undo": 7, "build": 14,
}
# The corpus `native` has more edits of build files and options.
NATIVE_KINDS = KINDS | {"option": 18, "artifact": 16, "trace": 10, "hash": 8, "import_add": 6, "module_rename": 2,
                        "toolchain": 5, "manifest": 3, "checkout": 3}
# The corpus `exe` also has edits of the settings of an executable.
EXE_KINDS = NATIVE_KINDS | {"option": 6, "exe_option": 18}

# The corpus `gate` has more edits of the dependencies.
GATE_KINDS = KINDS | {"body": 14, "manifest": 10, "checkout": 12, "lean_config": 6, "toolchain": 5, "artifact": 12,
                      "trace": 12, "files_gone": 6}

# Scripts with fixed edits: a library that needs a static library, whose
# trace is part of the trace of each module of the library. After a build,
# Lake makes the static library again, with other or with the same bytes.
NEED = [("set", "Extra", "needs", '["Loose:static"]'), ("lake",)]
FIXED = {
    ("native", 9001): [*NEED, ("text", "Loose.lean", "DepA.tool", "DepA.tool + 1")],
    ("native", 9002): [*NEED, ("set", "Loose", "moreLeancArgs", '["-DZAN=1"]')],
    ("native", 9003): [*NEED, ("gone", "*Loose.a")],
    ("native", 9004): NEED,
}


class Editor:
    """The edits of one script. Each edit has its own random numbers."""

    def __init__(self, world, targets, cache):
        self.w, self.p, self.targets, self.cache = world, world.project, targets, cache
        self.multi = world.args.corpus != "batteries"
        self.exe = world.args.corpus == "exe"
        self.native = world.args.corpus in ("native", "exe")
        self.deps = [self.p / ".lake/packages" / world.named(name) for name in ("depa", "depb")]
        self.history = [self.sources()]
        self.builds = []

    # The sources: each file that is not in a `.lake` or `.git` directory.
    def sources(self):
        out = {}
        for top, dirs, files in os.walk(self.p):
            dirs[:] = sorted(d for d in dirs if d not in (".lake", ".git"))
            for f in sorted(files):
                path = pathlib.Path(top) / f
                if path.suffix in (".lean", ".toml", ".json") or f == "lean-toolchain":
                    out[str(path.relative_to(self.p))] = path.read_bytes()
        return out

    def modules(self, package=None):
        """Each module of the workspace that is on the disk: name to path."""
        out = {}
        roots = [self.p, self.p / "depc"] if self.multi else [self.p]
        if self.multi and package == "all":
            roots += self.deps
        tops = ("Multi", "Extra", "Loose", "Main", "DepA", "DepB", "DepC", "Mathlib", "Batteries", "BatteriesTest", "App")
        for root in roots:
            for top in tops:
                paths = [root / f"{top}.lean", *sorted((root / top).rglob("*.lean"))]
                for path in paths:
                    if path.is_file():
                        out[".".join(path.relative_to(root).with_suffix("").parts)] = path
        return out

    def graph(self, package="all"):
        return {m: {i[2] for i in IMPORT.findall(read(p))} for m, p in self.modules(package).items()}

    def pick(self, r, mods=None):
        """A module. In Batteries mostly one that few modules import, so
        that Lake does not build most of the library each time."""
        mods = sorted(mods if mods is not None else self.modules())
        if not mods:
            raise Skip
        if self.multi or r.random() < 0.05:
            return r.choice(mods)
        up = importers(self.graph())
        few = [m for m in mods if len(up.get(m, ())) <= 12]
        return r.choice(few or mods)

    def write(self, path, text):
        put(path, text)

    # --- sources

    def body(self, r):
        m = self.pick(r)
        path, text = self.modules()[m], None
        text = read(path)
        n = r.randrange(10**9)
        kind = r.randrange(3)
        if kind == 0 and (found := re.search(r"Nat := (\d+)$", text, re.MULTILINE)):
            text = text[: found.start(1)] + str(n % 1000 + 10) + text[found.end(1):]
        elif kind == 1:
            text = ensure_newline(text) + f"private theorem zan_p{n} : True := trivial\n"
        else:
            text = ensure_newline(text) + f"/-- A test. -/\ntheorem zan_t{n} : True := trivial\n"
        self.write(path, text)
        return f"body of {m} ({kind})"

    def error(self, r):
        m = self.pick(r)
        path = self.modules()[m]
        self.write(path, ensure_newline(read(path)) + f"theorem zan_bad{r.randrange(10**9)} : False := trivial\n")
        return f"an error in {m}"

    def comment(self, r):
        m = self.pick(r)
        path = self.modules()[m]
        text, n = read(path), r.randrange(10**9)
        kind = r.randrange(4)
        if kind == 0:
            text = f"-- first {n}\n" + text
        elif kind == 1:
            text = ensure_newline(text) + f"-- last {n}\n"
        elif kind == 2:
            text = ensure_newline(text) + "\n"
        else:
            text = text.replace("\r\n", "\n") if "\r\n" in text else text.replace("\n", "\r\n")
        self.write(path, text)
        return f"comment or space in {m} ({kind})"

    def import_add(self, r):
        graph = self.graph()
        m = self.pick(r)
        path = self.modules()[m]
        text = read(path)
        up = importers(graph)
        others = [o for o in sorted(graph) if o != m and o not in up.get(m, ()) and o not in graph[m]]
        others = [o for o in others if o.split(".")[0] not in ("Main", "BatteriesTest")]
        mods = self.modules("all")
        if HEADER.match(text) and r.random() < 0.9:
            others = [o for o in others if HEADER.match(read(mods[o]))]
        x = r.random()
        if x < 0.04:
            other = "Zan.Nothing"
        elif x < 0.08 and up.get(m):
            other = r.choice(sorted(up[m]))  # an import cycle
        elif x < 0.2:
            other = r.choice(["Init.Data.List.Basic", "Lean.Data.Json", "Std.Data.HashMap"])
        elif others:
            other = r.choice(others)
        else:
            raise Skip
        prefix = r.choice(["", "", "public ", "meta ", "all"]) if HEADER.match(text) else ""
        line = f"import all {other}\n" if prefix == "all" else f"{prefix}import {other}\n"
        self.write(path, add_import(text, line))
        return f"{line.strip()} in {m}"

    def import_remove(self, r):
        mods = {m: p for m, p in self.modules().items() if IMPORT.search(read(p))}
        m = self.pick(r, mods)
        text = read(mods[m])
        found = r.choice(list(IMPORT.finditer(text)))
        end = found.end() + (2 if text[found.end():].startswith("\r\n") else 1)
        self.write(mods[m], text[: found.start()] + text[end:])
        return f"no {found.group(0).strip()} in {m}"

    def module_add(self, r):
        n = r.randrange(10**6)
        lib = r.choice(["Multi", "Extra", "depc/DepC"] if self.multi else ["Batteries/Data", "BatteriesTest"])
        path = self.p / lib / f"New{n}.lean"
        name = ".".join((lib.removeprefix("depc/")).split("/") + [f"New{n}"])
        head = r.choice(["", "module\npublic section\n"])
        self.write(path, f"{head}def zan_new{n} : Nat := {n}\n")
        user = ""
        if r.random() < 0.7:
            m = self.pick(r)
            mods = self.modules()
            if m != name:
                self.write(mods[m], add_import(read(mods[m]), f"import {name}\n"))
                user = f", imported by {m}"
        return f"new module {name}{user}"

    def module_rename(self, r):
        m = self.pick(r)
        mods = self.modules()
        new = f"{m}R{r.randrange(100)}"
        path = mods[m].with_name(new.split(".")[-1] + ".lean")
        os.rename(mods[m], path)
        fix = r.random() < 0.75
        if fix:
            for other in self.modules().values():
                text = read(other)
                text2 = IMPORT.sub(lambda i: i.group(0).replace(m, new) if i.group(3) == m else i.group(0), text)
                if text2 != text:
                    self.write(other, text2)
        return f"{m} is now {new}{'' if fix else ', and the imports are not changed'}"

    def module_delete(self, r):
        m = self.pick(r)
        mods = self.modules()
        mods[m].unlink()
        fix = r.random() < 0.75
        if fix:
            for other in self.modules().values():
                text = read(other)
                text2 = "".join(
                    x for x in text.splitlines(True) if not ((i := IMPORT.match(x.rstrip("\r\n"))) and i.group(3) == m)
                )
                if text2 != text:
                    self.write(other, text2)
        return f"no module {m}{'' if fix else ', and the imports are not changed'}"

    def header(self, r):
        mods = self.modules()
        m = self.pick(r)
        text = read(mods[m])
        if HEADER.match(text):
            text = HEADER.sub(r"\1", text)
            text = IMPORT.sub(lambda i: f"import {i.group(3)}", text)
            what = "is not a `module` now"
        else:
            at = START.match(text).end()
            text = text[:at] + "module\n" + text[at:]
            what = "is a `module` now"
        self.write(mods[m], text)
        return f"{m} {what}"

    def touch(self, r):
        files = [self.p / f for f in self.sources()]
        path = r.choice(files) if self.multi else self.modules()[self.pick(r)]
        when = r.choice([0, -100, -10**8, 3600])
        t = time.time() + when
        os.utime(path, (t, t))
        return f"touch {path.relative_to(self.p)} ({when} s)"

    # --- configuration

    def option(self, r):
        path = self.p / "lakefile.toml"
        what = ""
        if self.multi and r.random() < 0.25:
            path = r.choice([self.p / "depc/lakefile.toml", self.deps[0] / "lakefile.toml"])
            what = f" of {path.parent.name}"
        if not path.is_file():
            raise Skip
        text = read(path)
        libs = re.findall(r'^\[\[lean_lib\]\]\r?\nname = "(\w+)"', text, re.MULTILINE)
        n = r.randrange(200, 900)
        both = [
            ("moreLeanArgs", f'["-DmaxRecDepth={n + 400}"]'),
            ("weakLeanArgs", f'["-DmaxHeartbeats={n}000"]'),
            ("moreLeancArgs", '["-O1"]'),
            ("moreServerOptions", "{linter.all = false}"),
            ("leanOptions", "{pp.funBinderTypes = true}"),
            ("leanOptions", "{weak.linter.nothing = true, maxSynthPendingDepth = 3}"),
            ("buildType", r.choice(['"debug"', '"minSizeRel"'])),
            ("platformIndependent", r.choice(["true", "false"])),
            ("precompileModules", r.choice(["true", "false"])),
        ]
        top = [("enableArtifactCache", r.choice(["true", "false"])), ("version", f'"0.{n}.0"'),
               ("description", f'"text {n}"'), ("allowImportAll", "true"), ("srcDir", '"."'),
               ("testDriver", '"Extra"')]
        x = r.random()
        if x < 0.12:
            put(path, text + f"\n# a comment {n}\n")
            return f"comment in the lakefile{what}"
        if self.native and r.random() < 0.5:
            both = top = [
                ("moreLeancArgs", r.choice(['["-O1"]', '["-DZAN=1"]', '["-O2", "-g"]', "[]"])),
                ("buildType", r.choice(['"debug"', '"minSizeRel"', '"relWithDebInfo"', '"release"'])),
                ("weakLeancArgs", '["-DZAN_WEAK"]'),
                ("moreLinkArgs", f'["{LINK_ARG}"]'),
            ]
        if x < 0.5 or not libs:
            key, value = r.choice(both + top)
            put(path, set_top(text, key, value))
            return f"{key} = {value} in the lakefile{what}"
        lib = r.choice(libs)
        if self.multi and x < 0.65 and not what:
            key, value = r.choice([
                ("globs", '["Extra.*"]' if lib == "Extra" else f'["{lib}"]'),
                ("globs", '["Multi", "Multi.+"]' if lib == "Multi" else '["Extra.One"]'),
                ("roots", f'["{lib}"]'), ("defaultFacets", '["static"]'), ("needs", '["Loose"]'),
                ("defaultFacets", '["leanArts"]'),
            ])
        else:
            key, value = r.choice(both)
        put(path, set_in(text, lib, key, value))
        return f"{key} = {value} in the library {lib}{what}"

    def exe_option(self, r):
        """A setting of an executable."""
        path = self.p / "lakefile.toml"
        if not path.is_file():
            raise Skip
        text = read(path)
        exe = r.choice(["tool", "app"])
        key, value = r.choice([
            ("supportInterpreter", r.choice(["true", "false"])),
            ("moreLinkArgs", r.choice([f'["{LINK_ARG}"]', '["-L."]', "[]"])),
            ("weakLinkArgs", '["-L./weak"]'),
            ("moreLeancArgs", r.choice(['["-O1"]', '["-DZAN=1"]', "[]"])),
            ("buildType", r.choice(['"debug"', '"minSizeRel"', '"release"'])),
            ("exeName", f'"{exe}-{r.randrange(3)}"'),
            ("root", r.choice(['"Main"', '"App"', '"Loose"', '"Main"'])),
            ("needs", '["Loose:static"]'),
            ("extraDepTargets", '["Loose"]'),
            ("moreLeanArgs", '["-DmaxRecDepth=700"]'),
        ])
        put(path, set_in(text, exe, key, value, "lean_exe"))
        return f"{key} = {value} in the executable {exe}"

    def lean_config(self, r):
        path = self.deps[1] / "lakefile.lean"
        if not self.multi or not path.is_file():
            raise Skip
        text = read(path)
        if r.random() < 0.4:
            put(path, text + f"\n-- a comment {r.randrange(10**6)}\n")
            return "comment in the lakefile.lean of depb"
        put(path, text.replace("`autoImplicit, false", r.choice(["`autoImplicit, true", "`relaxedAutoImplicit, false"])))
        return "option in the lakefile.lean of depb"

    def toolchain(self, r):
        if not self.multi and r.random() < 0.7:
            raise Skip  # each build of Batteries from nothing takes minutes
        path = self.p / "lean-toolchain"
        old = self.w.tag()
        new = r.choice([t for t in self.w.tags if t != old] * 3 + [old])
        put(path, f"leanprover/lean4:{new}{r.choice(['', chr(10), chr(10) * 2])}")
        return f"toolchain {old} to {new}"

    def manifest(self, r):
        path = self.p / "lake-manifest.json"
        if not self.multi or not path.is_file():
            raise Skip
        data = json.loads(read(path))
        git = [p for p in data.get("packages", ()) if p.get("type") == "git"]
        if not git:
            raise Skip
        pkg = r.choice(git)
        x = r.random()
        if x < 0.7:
            i = r.randrange(4)
            pkg["rev"] = self.w.revs[pkg["name"]][i]
            what = f"rev of {pkg['name']} is t{i}"
        elif x < 0.8:
            pkg["inputRev"] = "t1"
            what = f"inputRev of {pkg['name']} is t1"
        elif x < 0.9:
            what = "other spaces"
        else:
            path.unlink()
            return "no manifest"
        put(path, json.dumps(data, indent=r.choice([1, 2, 4])) + "\n")
        return f"manifest: {what}"

    def checkout(self, r):
        at = r.choice(self.deps)
        name = at.name
        if not self.multi or not at.is_dir():
            raise Skip
        x = r.random()
        mod = self.w.named("DepA" if at == self.deps[0] else "DepB")
        if x < 0.55:
            i = r.randrange(1, 4)
            run(["git", "checkout", "-q", "--detach", self.w.revs[name][i]], at, self.w.env(None), check=False)
            return f"checkout of {name} at t{i}"
        if x < 0.8:
            path = r.choice(sorted((at / mod).glob("*.lean")) or [at / f"{mod}.lean"])
            put(path, ensure_newline(read(path)) + f"theorem zan_d{r.randrange(10**9)} : True := trivial\n")
            return f"{path.stem} in the checkout of {name} has a change"
        if x < 0.9:
            put(at / mod / "Untracked.lean", "def zan_untracked : Nat := 1\n")
            return f"a new file in the checkout of {name}"
        delete_dir(at)
        return f"no checkout of {name}"

    # --- build files

    def build_files(self, pattern):
        tops = [self.p, self.p / "depc", *sorted((self.p / ".lake/packages").glob("*"))]
        if self.w.gate:
            tops = tops[2:]  # the gate looks at the dependencies only
        out = []
        for top in tops:
            out += [f for f in (top / ".lake/build").rglob("*") if re.search(pattern, f.name) and f.is_file()]
        if not self.multi:
            few = {m for m, up in importers(self.graph()).items() if len(up) <= 12} | {"BatteriesTest"}
            lib = self.p / ".lake/build/lib/lean"
            keep = [f for f in out if lib in f.parents and
                    ".".join([*f.relative_to(lib).parent.parts, f.name.split(".")[0]]) in few]
            out = keep or out
        if not out:
            raise Skip
        return sorted(out)

    def artifact(self, r):
        ext = r.choice(["olean", "olean", "olean", "ilean", r"olean\.server", r"olean\.private", "c", "ir", "setup.json"])
        if self.native and r.random() < 0.7:
            ext = r.choice(["c", r"c\.o\.export", r"c\.o\.export", "a"])
        ext = rf"\.{ext}$"
        if self.exe and r.random() < 0.5:
            ext = r"^(tool|app)(-\d)?(\.exe)?$"
        path = r.choice(self.build_files(ext))
        kind = r.randrange(5)
        data = path.read_bytes()
        if kind <= 1:
            delete(path)
        elif kind == 2:
            change(path, data[: len(data) // 2])
        elif kind == 3:
            other = r.choice(self.build_files(ext))
            if imports_itself(self.graph(), built_module(path), built_module(other)):
                raise Skip
            change(path, other.read_bytes())
        else:
            change(path, data)
        what = ["deleted", "deleted", "truncated", "replaced by another", "written again"][kind]
        return f"{path.relative_to(self.p)} {what}"

    def trace(self, r):
        path = r.choice(self.build_files(r"\.trace$"))
        data = path.read_bytes()
        kind = r.randrange(9)
        if kind == 0:
            delete(path)
            what = "deleted"
        elif kind == 1:
            change(path, data[: len(data) // 2])
            what = "truncated"
        elif kind == 2:
            change(path, r.choice([b"", b"\n", b"not json", b"{}", b"[]", b"null", b'"x"', b"1234567890"]))
            what = "damaged"
        elif kind == 3:
            os.utime(path, (10**9, 10**9))
            what = "older time"
        elif kind == 4:
            try:
                old = json.loads(data)
                change(path, json.dumps({k: old[k] for k in ("depHash", "log") if k in old}).encode())
            except (ValueError, TypeError):
                raise Skip from None
            what = "with only depHash and log"
        elif kind == 5:
            rel = path.relative_to(self.p)
            old = self.w.base / "project" / rel
            if not old.is_file():
                raise Skip
            delete(path)
            shutil.copy2(old, path)
            what = "from the first build"
        elif kind == 6:
            change(path, re.sub(rb'"depHash": *"[0-9a-f]{4}', b'"depHash":"0000', data))
            what = "with another depHash"
        elif kind == 7:
            text = data.decode("utf-8", "replace")
            change(path, re.sub(r'"schemaVersion": *"[^"]*"', '"schemaVersion":"2025-01-01"', text).encode())
            what = "with an old schemaVersion"
        else:
            other = r.choice(self.build_files(r"\.trace$"))
            change(path, other.read_bytes())
            what = f"replaced by {other.name}"
        return f"{path.relative_to(self.p)} {what}"

    def hash(self, r):
        path = r.choice(self.build_files(r"\.hash$"))
        kind = r.randrange(6)
        data = path.read_bytes()
        if kind <= 1:
            delete(path)
        elif kind == 2:
            change(path, data[:7])
        elif kind == 3:
            change(path, r.choice([b"", b"not a hash 12345", data.upper(), data + b"\n", b" " + data]))
        elif kind == 4:
            change(path, b"0123456789abcdef")
        else:
            change(path, r.choice(self.build_files(r"\.hash$")).read_bytes())
        what = ["deleted", "deleted", "too short", "damaged", "another hash", "replaced by another"][kind]
        return f"{path.relative_to(self.p)} {what}"

    def files_gone(self, r):
        """All build files of a module, of a package, or the Lake config."""
        x = r.random()
        if x < 0.5:
            trace = r.choice(self.build_files(r"\.trace$"))
            for f in sorted(trace.parent.glob(trace.name.removesuffix(".trace") + ".*")):
                if f.is_file():
                    delete(f)
            return f"no {trace.relative_to(self.p)} and the files next to it"
        if x < 0.75:
            delete_dir(self.p / ".lake/config")
            return "no .lake/config"
        if not self.multi:
            raise Skip
        at = r.choice([self.p, self.p / "depc", *sorted((self.p / ".lake/packages").glob("*"))])
        delete_dir(at / ".lake/build")
        return f"no build directory of {at.name}"

    def old_build(self, r):
        """The build files of the first build, as from a cache of CI."""
        at = self.p / ".lake/build"
        delete_dir(at)
        copy(self.w.base / "project/.lake/build", at)
        return "the build directory of the first build"

    # --- time

    def undo(self, r):
        now = self.sources()
        others = [old for old in self.history if old != now]
        if not others:
            raise Skip
        old = r.choice(others)
        for f, data in sorted(old.items()):
            if now.get(f) != data:
                (self.p / f).parent.mkdir(parents=True, exist_ok=True)
                (self.p / f).write_bytes(data)
        for f in sorted(set(now) - set(old)):
            (self.p / f).unlink()
        return f"undo to step {self.history.index(old)}"

    def build(self, r):
        targets = self.targets if r.random() < 0.7 else [self.pick(r)]
        code, out = self.w.lake(self.cache, "build", *targets)
        self.builds.append(out)
        self.w.plan(self.cache, self.targets, index=True)
        return f"lake build {' '.join(targets)} (status {code})"

    def fixed(self, what, *args):
        """One edit of a script in FIXED."""
        if what == "set":
            path = self.p / "lakefile.toml"
            put(path, set_in(read(path), *args))
        elif what == "text":
            path = self.p / args[0]
            put(path, read(path).replace(args[1], args[2]))
        elif what == "gone":
            found = list((self.p / ".lake/build/lib").glob(args[0]))
            if not found:
                sys.exit(f"no file {args[0]}")
            for path in found:
                delete(path)
        else:
            code, out = self.w.lake(self.cache, "build", *self.targets)
            self.builds.append(out)
            if code != 0:
                sys.exit(f"the build of a fixed script failed:\n{out[-4000:]}")
        return what, " ".join(args)

    def step(self, seed):
        """One edit. If it does not fit, another kind takes its place."""
        r = random.Random(seed)
        for _ in range(20):
            kinds = EXE_KINDS if self.exe else NATIVE_KINDS if self.native else GATE_KINDS if self.w.gate else KINDS
            kind = r.choices(list(kinds), list(kinds.values()))[0]
            try:
                said = getattr(self, kind)(r)
            except Skip:
                continue
            state = self.sources()
            if state not in self.history:
                self.history.append(state)
            return kind, said
        return "none", "no edit fits"


def read(path):
    return path.read_bytes().decode("utf-8", "replace")


def ensure_newline(text):
    return text if text.endswith("\n") else text + "\n"


def add_import(text, line):
    found = list(IMPORT.finditer(text))
    if found:
        at = found[-1].end() + (1 if text[found[-1].end():].startswith("\r") else 0) + 1
        return text[:at] + line + text[at:] if at <= len(text) else text + "\n" + line
    head = HEADER.match(text)
    at = head.end() if head else START.match(text).end()
    return text[:at] + line + text[at:]


def importers(graph):
    """Each module, with all modules that import it, also through others."""
    up = collections.defaultdict(set)
    for m, imports in graph.items():
        for i in imports:
            up[i].add(m)
    out = {}
    for m in graph:
        seen, todo = set(), [m]
        while todo:
            for n in up.get(todo.pop(), ()):
                if n not in seen:
                    seen.add(n)
                    todo.append(n)
        out[m] = seen
    return out


def built_module(path):
    """The module of a file in a `build/lib/lean` directory, or None."""
    parts = path.parts
    for i in range(len(parts) - 3, 0, -1):
        if parts[i - 1 : i + 2] == ("build", "lib", "lean"):
            return ".".join([*parts[i + 2 : -1], path.name.split(".")[0]])
    return None


def imports_itself(graph, module, other):
    """Is `module` in an import cycle if its `.olean` has the bytes of the one
    of `other`? Lean then reads the imports with no end, until the machine has
    no more memory. This is so with every build tool, so it shows nothing."""
    return other != module and other in importers(graph).get(module, ())


def set_top(text, key, value):
    """A key of the package: before the first table of the file."""
    if "\r\n" in text:
        return set_top(text.replace("\r\n", "\n"), key, value).replace("\n", "\r\n")
    line = f"{key} = {value}\n"
    text2, n = re.subn(rf"(?m)\A((?:(?!^\[).*\n)*?){key} = .*\n", lambda m: m.group(1) + line, text, count=1)
    if n:
        return text2
    if key == "leanOptions" and "\n[leanOptions]\n" in text:
        inner = "\n".join(re.split(r", *", value.strip("{}")))
        return text.replace("\n[leanOptions]\n", f"\n[leanOptions]\n{inner}\n", 1)
    return line + text


def set_in(text, lib, key, value, table="lean_lib"):
    """A key of the library or of the executable: after its name."""
    if "\r\n" in text:
        return set_in(text.replace("\r\n", "\n"), lib, key, value, table).replace("\n", "\r\n")
    head = f'[[{table}]]\nname = "{lib}"\n'
    at = text.index(head) + len(head)
    end = text.find("\n[", at)
    end = len(text) if end < 0 else end
    block = re.sub(rf"(?m)^{key} = .*\n?", "", text[at:end])
    return text[:at] + f"{key} = {value}\n" + block + text[end:]


# ----------------------------------------------------------------- compare


def jobs(log):
    """The verb of each module job in the output of `lake build -v`, as
    `zan-dev plan-check` reads it."""
    out = {}
    for line in log.splitlines():
        found = JOB.match(line)
        if not found or found[2] + found[3] == "job computation" or ":" in found[2]:
            continue
        out[found[2]] = found[1]
    return out


def others(log):
    """The jobs that built or restored a file that is not of a module job,
    such as a shared library or an object file."""
    return sorted(
        f"{found[1]} {found[2]}{re.sub(r' [(][0-9.]+m?s[)]', '', found[3])}".rstrip()
        for found in map(JOB.match, log.splitlines())
        if found and ":" in found[2] and ran(found[1]) in ("builds", "restores")
    )


def file_jobs(log, idle=(), paths=None):
    """What Lake did with each object file, static library and executable: the
    target as `zan plan` names it, and the verb of the job line. A file in
    `idle` that Lake "reused" is a file that it did not change.

    `paths` has the file of each target, as the plan names it. A "Replayed"
    job whose own log says "restored artifact from cache to: FILE", with
    exactly that file, restored the file (`REPLAYED_RESTORED`)."""
    out = {}
    fresh = None  # the target of the last job line, if Lake replayed it
    for line in log.splitlines():
        found = JOB.match(line)
        if not found:
            file = (paths or {}).get(fresh)
            if file and line == f"trace: restored artifact from cache to: {file}":
                out[fresh] = REPLAYED_RESTORED
            continue
        fresh = None
        if (name := re.fullmatch(r"(\S+:(?:c\.o|static)) [(](with|without) exports[)].*", found[2] + found[3])):
            facet = {"c.o": ("c.o.export", "c.o.noexport"), "static": ("static.export", "static")}[name[1].rsplit(":", 1)[1]]
            target = f"{name[1].rsplit(':', 1)[0]}:{facet[name[2] == 'without']}"
            out[target] = found[1]
        elif found and re.fullmatch(r"[^:]+:exe", found[2]):
            target = found[2]
            out[target] = found[1]
        else:
            continue
        if found[1] == "Reused" and target in idle:
            out[target] = "Replayed"
        elif found[1] in FRESH:
            fresh = target
    return out


def restored_modules(log):
    """The modules that Lake replayed and for which it also put a file back
    from the artifact cache, such as an `.ilean`. The label is "Replayed", and
    only the log of the job names the file."""
    out, fresh = set(), None
    for line in log.splitlines():
        if found := JOB.match(line):
            fresh = found[2] if found[1] in FRESH and ":" not in found[2] else None
        elif fresh and line.startswith("trace: restored artifact from cache to: "):
            file = line.replace("\\", "/").rsplit("/lib/lean/", 1)[-1]
            if re.fullmatch(rf"{re.escape(fresh.replace('.', '/'))}\.[a-z.]+", file):
                out.add(fresh)
    return out


def changed_modules(before, after):
    """The modules with a build file that is new, gone or not the same in the
    two results of `fingerprint`."""
    out = set()
    for file in before.keys() | after.keys():
        if before.get(file) != after.get(file):
            found = re.search(r"/build/(?:lib/lean|ir)/(.+)", file.replace("\\", "/"))
            if found:
                folder, _, name = found[1].rpartition("/")
                out.add(f"{folder}/{name.split('.')[0]}".strip("/").replace("/", "."))
    return out


def reused_again(log, changed):
    """The log, with "Replayed" for each module that Lake labels "Reused" but
    whose files are all as before. Lake prints "Reused" in each later run for
    a module that it once took from the cache with no trace, and does nothing
    then: the trace that it wrote has no log to replay."""
    lines = log.splitlines(keepends=True)
    for i, line in enumerate(lines):
        found = JOB.match(line)
        if found and found[1] == "Reused" and ":" not in found[2] and found[2] not in changed:
            lines[i] = line.replace("Reused", "Replayed", 1)
    return "".join(lines)


def idle(before, after):
    """The files that did not change between the two results of `stamps`. Lake prints "Reused" each time for a file
    that it once took from the cache, also when it changes nothing: the trace
    that it writes then has no log to replay
    (`SavedTrace.replayCachedIfUpToDate`)."""
    return {t for t, (file, cached, _) in after.items() if (file or cached) and after[t] == before[t]}


def stamps(plan, cache):
    """The content of each object file, static library and executable of the plan:
    the hash of the file, the hash of the file in Lake's artifact cache that
    its trace names, and the time and the hash of the trace. Lake removes an
    object file that it takes from the cache and does not put it back, so
    then only the cache has the content."""
    def sha(path):
        return path.is_file() and hashlib.sha256(path.read_bytes()).hexdigest()

    out = {}
    for f in plan["objects"] + plan["links"] if plan else ():
        trace = pathlib.Path(f["file"] + ".trace")
        cached = False
        if trace.is_file():
            try:
                name = json.loads(trace.read_bytes()).get("outputs")
            except (ValueError, AttributeError):
                name = None
            if isinstance(name, str) and re.fullmatch(r"[0-9a-f]{16}(\.\w+)*", name):
                cached = sha(cache / "artifacts" / name)
        out[f["target"]] = (sha(pathlib.Path(f["file"])), cached, trace.is_file() and [trace.stat().st_mtime_ns, sha(trace)])
    return out


def files(plan):
    """Each object file, static library and executable of the plan, with the
    name of a list of modules (`LISTS`) as its action."""
    return {f["target"]: (f["action"].replace("-", "_"), f.get("reason") or "") for f in plan["objects"] + plan["links"]}


def paths(plan):
    """The file of each object file, static library and executable of the plan."""
    if plan is None:
        return {}
    return {f["target"]: f["file"] for f in plan["objects"] + plan["links"] if f.get("file")}


LISTS = ("builds", "restores", "may_build", "mismatch", "unknown", "up_to_date")


def lists(plan):
    """Each module of the plan: its list and its entry."""
    out = {}
    for name in LISTS:
        for e in plan[name]:
            if isinstance(e, str):
                out[e] = (name, {})
            else:
                out[e["module"]] = (name, e)
    return out


def ran(verb):
    """What Lake did with a module, from the verb of its job line."""
    if verb in BUILT:
        return "builds"
    if verb in FRESH:
        return "fresh"
    if verb in RESTORED:
        return "restores"
    return "not reached" if verb is None or verb in STOPPED else verb.lower()


def moved(plan):
    """The packages whose files Lake changes before it builds."""
    return {
        e.get("package")
        for e in plan["unknown"]
        if e.get("kind") == "checkout" and "is in no package now" not in e["reason"]
    }


def under(module, lib):
    """Whether the module has the name of the library or a name under it."""
    return module == lib or module.startswith(f"{lib}.")


def broken_shared(log):
    """The libraries whose shared library Lake did not link, because one of
    their own modules failed."""
    found = [f for f in map(JOB.match, log.splitlines()) if f]
    failed = [f[2] for f in found if f[0].startswith("\u2716") and ":" not in f[2]]
    libs = {f[2].removesuffix(":shared") for f in found if f[1] in STOPPED and f[2].endswith(":shared")}
    return {lib for lib in libs if any(under(m, lib) for m in failed)}


def in_cycle(log):
    """The modules that Lake names in a build cycle. Lake does not build them."""
    out = set()
    for part in log.split("error: build cycle detected:\n")[1:]:
        for line in part.splitlines():
            if not line.startswith("  "):
                break
            found = re.fullmatch(r"  [^/]+/\+([^:]+):\w[\w.]*", line)
            if found:
                out.add(found[1])
    return out


def stopped_by_cycle(log):
    """The modules in a build cycle, and the modules that failed at the import
    of one of them. Lake does not build these either."""
    out, bad, job = in_cycle(log), collections.defaultdict(set), None
    for line in log.splitlines():
        if found := JOB.match(line):
            job = found[2] if found[0].startswith("\u2716") else None
        elif job and (found := re.fullmatch(r"error: .*: bad import '([^']+)'", line)):
            bad[job].add(found[1])
    while more := {m for m, imports in bad.items() if m not in out and imports & out}:
        out |= more
    return out


def cycle_stops_library(module, log, graph):
    """Whether only a build cycle keeps Lake from a module that no module
    imports. With `precompileModules`, Lake builds each module of a library
    for its shared library, and a module that imports one of the library asks
    for it. If that importer is in a cycle, or fails at the import of a module
    of one, Lake never starts the job of the shared library, and the log has
    no line for it."""
    lib = module.split(".")[0]
    found = [f for f in map(JOB.match, log.splitlines()) if f]
    if any(f[2].rsplit("/", 1)[-1] == f"{lib}:shared" for f in found):
        return False
    return any(under(n, lib) for m in stopped_by_cycle(log) if not under(m, lib) for n in reach(m, graph))


def unplanned_roots(plan):
    """The root modules of executables that zan says it does not plan. The
    plan does not have the modules that only such a root imports."""
    found = (re.match(r"the root module (\S+) of the executable ", part) for part in plan.get("not_planned", ()))
    return {f[1] for f in found if f}


def compare(plan, code, log, graph, no_build):
    """The faults, the count of each pair of verdicts, and the modules that
    are up to date for zan and that a failed build did not reach."""
    says, did = lists(plan), jobs(log)
    faults, pairs, unreached = [], collections.Counter(), []
    away = moved(plan)
    # A module that did not run: Lake runs a job only after its imports.
    stopped = {m for m in says if m not in did or did[m] in ("Building", *STOPPED)}
    # With `precompileModules`, a module also waits for the shared library of
    # an import, and that job can stop first.
    stopped |= {job.split(" ", 1)[1].split(":")[0] for job in others(log) if job.startswith("Building ")}
    broken = broken_shared(log)
    cycle, unplanned = in_cycle(log), unplanned_roots(plan)
    unplanned = unplanned.union(*(reach(m, graph) for m in unplanned))
    restored = restored_modules(log)
    for m in sorted(set(says) | set(did)):
        name, entry = says.get(m, ("no list", {}))
        # The new files of a package can have a module that zan cannot see.
        if name == "no list" and m.split(".")[0].lower() in away:
            name = "new files"
        elif name == "no list" and m in unplanned:
            name = "not planned"
        verb = did.get(m)
        lake = "restores" if m in restored else ran(verb)
        pairs[f"{name} / {lake}"] += 1
        why = entry.get("reason", "")
        users = {u for u in says if m in graph.get(u, ())}
        fault = None
        if name in ("up_to_date", "restores") and lake == "builds":
            fault = "MISSED"
        elif name == "no list":
            fault = "OTHER"
        elif name == "builds" and lake in ("fresh", "restores"):
            fault = "EXTRA"
        elif name == "builds" and lake == "not reached":
            # Right only if Lake stopped before it at an import, or, as in a
            # cycle through `needs`, stopped each importer before it asked
            # for the module.
            at_import = m not in graph or not did or reach(m, graph) & stopped - {m}
            # Or at the shared library of another library that it imports.
            at_import = at_import or m in cycle or any(
                under(n, lib) and not under(m, lib) for lib in broken for n in reach(m, graph)
            )
            if verb is None:
                at_import = at_import or (users <= stopped if users else cycle_stops_library(m, log, graph))
            if code == 0 or not at_import:
                fault = "OTHER"
        elif name == "restores":
            if lake not in ("restores", "fresh") or (entry.get("job") and (verb or "").lower() != entry["job"]):
                fault = "OTHER"
        elif name == "up_to_date" and lake != "fresh" and (did or code == 0):
            # In a build that fails, Lake can stop each importer first.
            if code == 0 or not users or users - stopped:
                fault = "OTHER"
            else:
                unreached.append(m)
        if fault:
            faults.append((fault, m, f"zan: {name}{f' ({why})' if why else ''}, Lake: {verb or 'no job line'}"))
    if no_build:
        stale = [n for n, _ in [*says.values(), *files(plan).values()] if n in ("builds", "may_build")]
        sure = plan["exact"]
        if code == 0 and "builds" in stale:
            faults.append(("EXTRA", "-", "zan: a file builds, Lake: --no-build is all right"))
        if code != 0 and sure and not stale and NO_BUILD in log:
            faults.append(("MISSED", "-", "zan: exact and nothing builds, Lake: --no-build says out-of-date"))
    return faults, pairs, unreached


def compare_files(plan, code, log, still):
    """As `compare`, for the object files, static libraries and executables.

    A build that fails can stop before a file that zan says Lake makes."""
    says, did = files(plan), file_jobs(log, still, paths(plan))
    faults, pairs = [], collections.Counter()
    for t in sorted(set(says) | set(did)):
        name, why = says.get(t, ("no list", ""))
        lake = ran(did.get(t))
        if lake not in ("builds", "restores"):
            lake = "does not build"
        if name == "no list":
            # The files of a shared library are not in the plan. Then a line of `not_planned` says so.
            if plan["not_planned"] or plan["unknown"] or lake == "does not build":
                continue
        kind = "executable" if t.endswith(":exe") else "static library" if ":static" in t else "object file"
        pairs[f"{kind}: {name} / {lake}"] += 1
        fault = None
        if name in ("up_to_date", "restores", "no list") and lake == "builds":
            fault = "MISSED"
        elif name in ("up_to_date", "no list") and lake == "restores":
            fault = "OTHER"
        elif name == "builds" and (lake == "restores" or lake == "does not build" and code == 0):
            fault = "EXTRA"
        elif name == "restores" and lake == "does not build" and code == 0:
            fault = "OTHER"
        if fault:
            faults.append((fault, t, f"zan: {name}{f' ({why})' if why else ''}, Lake: {did.get(t) or 'no job line'}"))
    return faults, pairs


def no_reason(plan, log, graph):
    """The modules that "may build" for zan, although Lake built no import
    of them. "May build" is right only if an import is not up to date."""
    did = jobs(log)
    idle = {m for m, verb in did.items() if ran(verb) == "fresh"}
    out = []
    for e in plan["may_build"]:
        imports = reach(e["module"], graph) - {e["module"]}
        if imports and imports <= idle:
            out.append(e["module"])
    return out


def project(plan, code, log, still):
    """The one decision for the project, of zan and of Lake.

    zan: "work" if a file surely builds or comes back from a cache,
    "nothing" if everything is up to date, or else why zan cannot tell.
    Lake, from `lake build --no-build`: "nothing", "work", "other work" if
    only another target is out of date, such as a shared library, or "fails"."""
    verbs = {ran(v) for v in [*jobs(log).values(), *file_jobs(log, still, paths(plan)).values()]}
    if restored_modules(log):
        verbs.add("restores")
    if code == 0:
        lake = "work" if "restores" in verbs else "nothing"
    elif NO_BUILD in log:
        lake = "work" if verbs & {"builds", "restores"} else "other work"
    else:
        lake = "fails"
    if plan is None:
        return "no plan", lake
    made = {action for action, _ in files(plan).values()}
    if plan["builds"] or plan["restores"] or made & {"builds", "restores"}:
        return "work", lake
    kinds = sorted({e.get("kind") or "other" for e in plan["unknown"]})
    if kinds or plan["mismatch"]:
        return f"cannot tell: {', '.join(kinds) or 'mismatch'}", lake
    if plan["may_build"] or "may_build" in made:
        return "cannot tell: only may build", lake
    if "unknown" in made:
        return "cannot tell: a file that Lake compiles or links", lake
    if plan["not_planned"]:
        return f"cannot tell: every module is up to date, but zan does not plan {', '.join(plan['not_planned'])}", lake
    return "nothing", lake


def lib_has(lib, module):
    """Whether the `lean_lib` table `lib` of a lakefile.toml has the module:
    a root, a module under a root, or a module of a glob
    (`LeanLib.isLocalModule`). A glob that is not a string has no module here."""
    if any(module == r or module.startswith(f"{r}.") for r in lib.get("roots", [lib.get("name")])):
        return True
    for glob in lib.get("globs", []):
        if not isinstance(glob, str):
            continue
        if glob.endswith(".+") and module.startswith(glob[:-1]):
            return True
        if glob.endswith(".*") and (module == glob[:-2] or module.startswith(glob[:-1])):
            return True
        if module == glob:
            return True
    return False


def need_stops(lakefile, log, graph=None):
    """The module jobs of `log` that a failed target of `needs` stopped: each
    as (module, executable), with the executable whose root it is, or None.

    Lake waits for the targets that a library or an executable needs before it
    reads the trace of one of its modules (`Module.recFetchSetup` awaits
    `lib.extraDep`, and `LeanLib.recBuildExtraDepTargets` in Lake's
    `Build/Library.lean` adds `needs` to it). If one fails, the module job ends
    with "Ran". A needed target of the root lakefile.toml failed if `log` has a
    line with ✖ for it or for a module of its library. It also failed if Lake
    stopped a module of its library at an import that failed, by the imports in
    `graph`: that module only has "Ran". Other targets and other packages never
    count."""
    try:
        import tomllib
        config = tomllib.loads(lakefile)
    except (ImportError, ValueError):
        return set()
    libs = {lib.get("name"): lib for lib in config.get("lean_lib", [])}
    failed = {found[2] for found in map(JOB.match, log.splitlines()) if found and found[0].startswith("✖")}
    failed |= {m for m, verb in jobs(log).items() if verb in STOPPED and (reach(m, graph or {}) - {m}) & failed}

    def broke(spec):
        if not isinstance(spec, str) or "/" in spec:
            return False
        if spec.startswith("+"):
            return any(job.split(":")[0] == spec[1:].split(":")[0] for job in failed)
        lib = libs.get(spec.split(":")[0])
        return lib is not None and any(
            job.split(":")[0] == lib["name"] or lib_has(lib, job.split(":")[0]) for job in failed
        )

    out = set()
    for m, verb in jobs(log).items():
        if verb not in STOPPED:
            continue
        for exe in config.get("lean_exe", []):
            if m == exe.get("root", exe.get("name")) and any(map(broke, exe.get("needs", []))):
                out.add((m, exe.get("name")))
        if any(lib_has(lib, m) and any(map(broke, lib.get("needs", []))) for lib in libs.values()):
            out.add((m, None))
    return out


def excuse(faults, stops, build, broken=()):
    """The faults without those of a module that a failed need stopped (see
    `need_stops`), and these modules. `stops` are the ones in the log of
    `lake build --no-build`: the real build `build` must then build the
    module, and reach the job of its executable. `broken` are the ones in the
    log of the real build, where the needed target does not compile: no run
    of Lake then gets to the module. Only "builds / not reached" faults go: a
    plain "Ran" stays a difference."""
    built, made = jobs(build), file_jobs(build)
    sure = {m for m, exe in stops if built.get(m) in BUILT and (exe is None or f"{exe}:exe" in made)}
    never = {m for m, _ in broken}
    keep, gone = [], []
    for f in faults:
        stopped = f[2] in never or f[0] == "no-build" and f[2] in sure
        if f[1] == "OTHER" and stopped and f[3].startswith("zan: builds") and f[3].endswith("Lake: Ran"):
            gone.append(f[2])
        else:
            keep.append(f)
    return keep, gone


def reach(m, graph):
    seen, todo = set(), [m]
    while todo:
        for n in graph.get(todo.pop(), ()):
            if n not in seen:
                seen.add(n)
                todo.append(n)
    return seen


def cannot(plan, log):
    """Why zan cannot tell, with the number of modules."""
    out = collections.Counter()
    if plan is None:
        text = re.sub(r"\s+", " ", log)
        found = re.search(r'"message":"((?:[^"\\]|\\.)*)"', text)
        out[f"no plan: {(found.group(1) if found else text)[:160]}"] = 1
        return out
    for e in plan["unknown"]:
        out[f"unknown: {e.get('kind') or 'other'}"] += 1
    if plan["may_build"]:
        out["may build: an import builds first"] += len(plan["may_build"])
    if plan["mismatch"]:
        out["mismatch"] += len(plan["mismatch"])
    for target, (action, why) in files(plan).items():
        if action == "may_build":
            out["may build: a file that Lake compiles or links"] += 1
        elif action == "unknown":
            out[f"unknown file: {re.sub(r'[Tt]he module .*|[Tt]he object file of .*', 'its input', why)[:80]}"] += 1
    for part in plan["not_planned"]:
        out[f"not planned: {part.split(':', 1)[-1].strip()[:80]}"] += 1
    return out


def fingerprint(project):
    out = {}
    for top, dirs, files in os.walk(project):
        dirs[:] = [d for d in dirs if d not in (".git", "zan")]
        for f in files:
            if f.startswith("zan-trace-index"):
                continue
            st = os.lstat(os.path.join(top, f))
            out[os.path.join(top, f)] = (st.st_size, st.st_mtime_ns)
    return out


def gate_says(log):
    """What the build gate did, from the output of the `lake` proxy with `-v`:
    it stopped, it could not tell, or it let Lake run."""
    if "error[Z0201]" in log:
        return "stops"
    lines = [line for line in log.splitlines() if re.match(r"(warning|note): ", line)]
    if any(re.search(r"build gate|cannot (tell|check|plan)|does not (know|check|plan)", line) for line in lines):
        return "unsure"
    return "runs"


def is_idle(plan):
    """Whether the plan says that everything is up to date."""
    if plan is None or plan["not_planned"]:
        return False
    made = [said for said, _ in lists(plan).values()] + [said for said, _ in files(plan).values()]
    return bool(made) and all(said == "up_to_date" for said in made)


def shown(log):
    """What `lake build` shows, without its last line. zan does not look for
    local changes in the clone of a package. That warning has a second line
    with the directory of the clone."""
    log = re.sub(r"(?m)^.*: repository has local changes:\n +.*\n", "", log)
    return [line for line in log.splitlines()
            if line.strip() and not re.match(r"Build completed successfully", line)]


def changed(before, after):
    """The files that `lake build` changed, without two kinds of files that
    zan leaves to the next run of Lake: a `.hash` file that is damaged or
    gone, and Lake's compiled copy of a lakefile in `.lake/config`, which
    Lake makes again after each edit of the lakefile. Lake writes both also
    when it has nothing to build."""
    return sorted(f for f in before.keys() | after.keys()
                  if before.get(f) != after.get(f) and not f.endswith(".hash")
                  and "/.lake/config/" not in f.replace("\\", "/"))


def answers(world, cache, targets):
    """Run `zan build`. If it says that all is up to date with no run of Lake,
    the real Lake must have nothing to do and nothing to show. Return who
    answered, the fault or `None`, and the logs."""
    before = fingerprint(world.project)
    code, said = world.build(cache, *targets)
    if not re.search(r"^Up to date \(", said, re.MULTILINE):
        return "Lake", None, said
    fault = None
    if code != 0 or fingerprint(world.project) != before:
        fault = f"zan build answers with exit code {code}, or changed a file"
    code, log = world.lake(cache, "build", *targets)
    if code != 0 or shown(log):
        fault = f"zan build says up to date, and lake build exits with {code}: {' / '.join(shown(log)[:3])}"
    elif files := changed(before, fingerprint(world.project)):
        fault = f"zan build says up to date, and lake build changes {' '.join(files[:3])}"
    return "zan", fault, f"{said}\n==== lake build\n{log}"


def judge(said, built, code):
    """The fault of the gate, or `None`, and the name of the case. `built` has
    the modules of the dependencies that the real Lake built, and `code` is
    its exit code."""
    case = f"{said}, Lake {'builds' if built else 'builds none' if code == 0 else 'builds none and fails'}"
    if said == "stops" and not built and code == 0:
        return ("build", "FALSE STOP", "-", "the gate stops, and Lake builds no module of the dependencies"), case
    if said == "runs" and built:
        return ("build", "NO STOP", built[0], f"the gate says nothing, and Lake builds {len(built)} modules of the dependencies"), case
    return None, case


# ------------------------------------------------------------------ scripts


def script(world, seed, only=None, logs=None):
    """Run script SEED. `only` has the numbers of the edits to run."""
    r = random.Random(f"{world.args.corpus}/{seed}")
    count = r.choice([1, 2, 2, 3, 3, 4, 4, 5, 6])
    cache = r.choices([None, "true", "false"], [75, 20, 5])[0]
    if world.args.corpus == "native":
        some = ["Multi", "Extra", "Multi:static", "Extra:static"]
        choices = [some] * 5 + [["Multi:static"]] * 3 + [
            [*some, "Loose:static", "tool"], ["depa/DepA:static", "Multi"], ["Multi:static.export", "Multi:static"],
            ["Loose:static"], ["depa/DepA:static", "depb/DepB:static", "Extra:static"], []]
    elif world.args.corpus == "exe":
        choices = [["tool", "app"]] * 5 + [["app"]] * 3 + [
            ["tool"], ["tool:exe", "app:exe"], ["Multi", "Extra", "app"], ["app", "Extra:static", "Multi:static"], []]
    elif world.args.corpus in ("multi", "gate"):
        every = ["Multi", "Extra", "Loose", "tool"]
        choices = [every] * 8 + [[], [], ["Multi.Top"], ["Extra", "tool"], ["Extra.Two"], ["Multi", world.named("depa/DepA")]]
    else:
        choices = [["Batteries", "BatteriesTest"]] * 7 + [["Batteries"], ["Batteries.Data.List.Lemmas"], []]
    targets = r.choice(choices)
    steps = FIXED.get((world.args.corpus, seed))
    if steps:
        count, cache, targets = len(steps), None, ["Extra"]
    start = time.time()
    world.reset()
    # Its own random numbers, so that the edits of a seed stay the same.
    got = world.gate and random.Random(f"gate-cache/{seed}").random() < 0.6
    if got:
        world.as_from_cache()
    editor = Editor(world, targets, cache)
    edits = []
    for i in range(count):
        if only is None or i in only:
            edit = editor.fixed(*steps[i]) if steps else editor.step(f"{world.args.corpus}/{seed}/{i}")
            edits.append((i, *edit))
    result = {"corpus": world.args.corpus, "seed": seed, "targets": targets, "cache": cache,
              "toolchain": world.tag(), "edits": edits, "faults": [], "pairs": {}, "cannot": {},
              "unreached": {}, "project": {}, "others": {}, "files": {}, "reused": {}, "gate": None, "cache_get": got, "idle": {}}
    pairs = collections.Counter()
    unsure = collections.Counter()
    out = {}

    def check(name, plan, code, log, no_build, graph, before, was):
        now = stamps(plan, world.live / "lake-cache")
        log = reused_again(log, changed_modules(was, fingerprint(world.project)))
        still = idle(before, now)
        result["others"][name] = others(log)
        reused = {t for t, verb in file_jobs(log).items() if verb == "Reused"}
        result["reused"][name] = {"same": len(reused & still), "changed": sorted(reused - still),
                                   "stamps": {t: [before.get(t), now.get(t)] for t in sorted(reused)}}
        if plan is not None:
            faults, some, unreached = compare(plan, code, log, graph, no_build)
            more, result["files"][name] = compare_files(plan, code, log, still)
            result["faults"] += [(name, *f) for f in faults + more]
            if unreached:
                result["unreached"][name] = unreached
            pairs.update({f"{name}: {k}": v for k, v in some.items()})
            if name == "build":
                result["faults"] += [
                    (name, "OTHER", m, "zan: may_build, Lake: built no import of it")
                    for m in no_reason(plan, log, graph)
                ]
        else:
            pairs.update(f"{name}: no plan / {ran(verb)}" for verb in jobs(log).values())
        if no_build:
            result["project"][name] = says = project(plan, code, log, still)
            if says[0] == "nothing" and says[1] != "nothing" or says == ("work", "nothing"):
                kind = "MISSED" if says[0] == "nothing" else "EXTRA"
                result["faults"].append((name, kind, "-", f"the project: zan: {says[0]}, Lake: {says[1]}"))

    def index(name, plan, text):
        """The plan with the trace index must be the same. On Windows zan has
        no index, so this only makes the plan a second time."""
        other, out[f"{name}-index"] = world.plan(cache, targets, index=True)
        same = other == plan if plan is not None else other is None and cannot(None, text) == cannot(None, out[f"{name}-index"])
        if not same:
            what = "one of the two has no plan"
            if plan is not None and other is not None:
                a, b = lists(plan), lists(other)
                a.update(files(plan))
                b.update(files(other))
                diff = sorted(m for m in set(a) | set(b) if a.get(m) != b.get(m))
                what = "; ".join(f"{m}: {a.get(m)}, with the index {b.get(m)}" for m in diff[:3]) or "another field"
            result["faults"].append((name, "INDEX", "-", what))

    graph = editor.graph()
    before = fingerprint(world.project)
    plan, out["plan"] = world.plan(cache, targets)
    if fingerprint(world.project) != before:
        result["faults"].append(("plan", "OTHER", "-", "zan plan changed files of the project"))
    index("plan", plan, out["plan"])
    unsure.update(cannot(plan, out["plan"]))
    saved = world.top / "saved"
    delete_dir(saved)
    copy(world.live, saved)

    def again(name):
        """`zan build` when there may be nothing to do."""
        who, fault, out[name] = answers(world, cache, targets)
        result["idle"][name] = who
        if fault:
            result["faults"].append((name, "NOT IDLE", "-", fault))

    if is_idle(plan):
        again("idle")
        delete_dir(world.live)
        copy(saved, world.live)
    before = stamps(plan, world.live / "lake-cache")
    was = fingerprint(world.project)
    code, out["no-build"] = world.lake(cache, "build", "--no-build", "-v", *targets)
    check("no-build", plan, code, out["no-build"], True, graph, before, was)
    lakefile = world.project / "lakefile.toml"
    needs = read(lakefile) if lakefile.is_file() else ""
    delete_dir(world.live)
    move(saved, world.live)
    before = stamps(plan, world.live / "lake-cache")
    was = fingerprint(world.project)
    said = None
    if world.gate:
        copy(world.live, saved)
        manifest = (world.project / "lake-manifest.json").exists()
        code, out["gate"] = world.gated(cache, "build", "-v", *targets)
        # Lake chooses the packages first, so the gate has nothing to check.
        said = gate_says(out["gate"]) if manifest else "no manifest"
        if said == "stops":
            if code == 0 or jobs(out["gate"]):
                result["faults"].append(("build", "OTHER", "-", f"the gate stops, but Lake ran (exit code {code})"))
            delete_dir(world.live)
            move(saved, world.live)
        else:
            delete_dir(saved)
            out["build"] = out["gate"]
    if said in (None, "stops"):
        code, out["build"] = world.lake(cache, "build", "-v", *targets)
    result["status"] = code
    if said:
        built = sorted(m for m, verb in jobs(out["build"]).items()
                       if verb in BUILT and m.split(".")[0] in ("Mathlib", "Batteries"))
        fault, result["gate"] = judge(said, built, code)
        result["faults"] += [fault] if fault else []
    check("build", plan, code, out["build"], False, graph, before, was)
    if plan is None and code == 0:
        result["no_plan_but_builds"] = True
    # The state after the build.
    plan2, out["plan-after"] = world.plan(cache, targets)
    index("plan-after", plan2, out["plan-after"])
    before = stamps(plan2, world.live / "lake-cache")
    was = fingerprint(world.project)
    code2, out["no-build-after"] = world.lake(cache, "build", "--no-build", "-v", *targets)
    check("after", plan2, code2, out["no-build-after"], True, editor.graph(), before, was)
    stops, broken = (need_stops(needs, out[name], graph) for name in ("no-build", "build"))
    result["faults"], result["need_stops"] = excuse(result["faults"], stops, out["build"], broken)
    again("idle-after")
    if is_idle(plan2) and result["idle"]["idle-after"] == "Lake":
        result["idle"]["idle-after"] = "Lake, and the plan has no work"
    if plan2 is None and code2 == 0:
        result["no_plan_after"] = cannot(plan2, out["plan-after"]).most_common(1)[0][0]
    result["pairs"], result["cannot"] = dict(pairs), dict(unsure)
    result["modules"] = len(lists(plan)) if plan else 0
    result["seconds"] = round(time.time() - start, 1)
    if logs is not None:
        for i, text in enumerate(editor.builds):
            out[f"middle-{i}"] = text
        for name, text in out.items():
            put(logs / f"{name}.log", text)
        put(logs / "result.json", json.dumps(result, indent=1))
        put(logs / "sources.txt", "".join(
            f"==== {f}\n{d.decode('utf-8', 'replace')}\n" for f, d in editor.sources().items()
        ) if world.args.corpus != "batteries" else "")
    return result


def signature(result):
    return {(f[0], f[1]) for f in result["faults"]}


def shrink(world, seed, result, tries):
    """The smallest set of the edits that still gives a fault of this kind."""
    want = signature(result)
    keep = [e[0] for e in result["edits"]]
    best = result
    changed = True
    while changed and len(keep) > 1:
        changed = False
        for i in list(keep):
            if tries == 0:
                return keep, best
            tries -= 1
            less = [k for k in keep if k != i]
            now = script(world, seed, less)
            if signature(now) & want:
                keep, best, changed = less, now, True
                break
    return keep, best


def show(result):
    for i, kind, said in result["edits"]:
        print(f"    edit {i} {kind}: {said}")
    for f in result["faults"][:12]:
        print(f"    {f[1]} [{f[0]}] {f[2]}: {f[3]}")
    if len(result["faults"]) > 12:
        print(f"    and {len(result['faults']) - 12} more")


def self_test():
    """Check the rules that read Lake's labels, on short logs: each rule takes
    its case and leaves the opposite case a difference."""
    lib = "/p/.lake/build/lib/libmulti_Extra.a"
    job = "\u2139 [47/47] Replayed Extra:static (without exports)"
    restored = f"trace: restored artifact from cache to: {lib}"
    plan = {"objects": [], "links": [{"target": "Extra:static", "file": lib, "action": "restores"}],
            "not_planned": [], "unknown": []}
    # A replayed job whose log names its own file restored it.
    assert file_jobs(f"{job}\n{restored}\n", (), paths(plan)) == {"Extra:static": REPLAYED_RESTORED}
    assert compare_files(plan, 0, f"{job}\n{restored}\n", set())[0] == []
    # Another file, a line of the next job or no file in the plan: Lake replayed.
    other = restored.replace("Extra", "Multi")
    nxt = "\u2139 [48/48] Replayed Multi:static (without exports)"
    for log, where in [(f"{job}\n{other}\n", paths(plan)), (f"{job}\n{nxt}\n{restored}\n", paths(plan)),
                       (f"{job}\n{restored}\n", {})]:
        assert file_jobs(log, (), where)["Extra:static"] == "Replayed", log
    assert [f[0] for f in compare_files(plan, 0, f"{job}\n{other}\n", set())[0]] == ["OTHER"]

    # The build gate.
    assert gate_says("error[Z0201]: Lake would build 2 modules\n") == "stops"
    assert gate_says("note: the build gate of zan does not check this build: x\n\u2139 [1/1] Built A\n") == "unsure"
    assert gate_says("\u26a0 [1/1] Built A\nwarning: A.lean:1:1: declaration uses 'sorry'\n") == "runs"
    assert judge("stops", [], 0)[0][1] == "FALSE STOP"
    assert judge("runs", ["Mathlib"], 1)[0][1] == "NO STOP"
    for said, built, code in [("stops", ["Mathlib"], 0), ("stops", [], 1), ("no manifest", ["Mathlib"], 0), ("unsure", ["Mathlib"], 0), ("runs", [], 0)]:
        assert judge(said, built, code)[0] is None

    # "Reused" is work only if a file of the module changed.
    old = {"/p/.lake/build/lib/lean/Multi/Crlf.trace": (1, 1), "/p/.lake/build/ir/Multi.c": (1, 1), "/p/Loose.lean": (1, 1)}
    assert changed_modules(old, old) == set()
    assert changed_modules(old, {**old, "/p/.lake/build/lib/lean/Multi/Crlf.trace": (1, 2), "/p/Loose.lean": (2, 2)}) == {"Multi.Crlf"}
    assert changed_modules(old, {**old, "/p/.lake/build/lib/lean/Multi/Crlf.ilean.hash": (1, 1)}) == {"Multi.Crlf"}
    assert changed_modules(old, {f: v for f, v in old.items() if not f.endswith(".c")}) == {"Multi"}
    log = "\u2714 [5/7] Reused Multi.Crlf\n\u2714 [6/7] Reused Multi.Leaf:c.o\n\u2714 [7/7] Ran Multi.Crlf:irArts\n"
    plan = {"exact": True, "up_to_date": ["Multi.Crlf"], "objects": [], "links": [], "not_planned": [], "unknown": [],
            "builds": [], "restores": [], "may_build": [], "mismatch": []}
    again = reused_again(log, set())
    assert again == log.replace("Reused Multi.Crlf", "Replayed Multi.Crlf")
    assert reused_again(log, {"Multi.Crlf"}) == log
    assert compare(plan, 0, again, {}, True)[0] == []
    assert [f[:2] for f in compare(plan, 0, log, {}, True)[0]] == [("OTHER", "Multi.Crlf")]
    # zan says that Lake restores the module, but Lake changes nothing.
    says = {"up_to_date": [], "restores": [{"module": "Multi.Crlf", "reason": "Lake restores it", "job": "reused"}]}
    assert compare(plan | says, 0, log, {}, True)[0] == []
    assert [f[:2] for f in compare(plan | says, 0, again, {}, True)[0]] == [("OTHER", "Multi.Crlf")]

    # The `.olean` of `List` in the place of the one of `Basic` makes a cycle.
    lib_dir = pathlib.PurePosixPath("/p/.lake/build/lib/lean")
    assert built_module(lib_dir / "Multi/List.olean") == "Multi.List"
    assert built_module(lib_dir / "Multi.olean.private") == "Multi"
    assert built_module(pathlib.PurePosixPath("/p/.lake/build/ir/Multi/List.c")) is None
    graph = {"Multi": {"Multi.List"}, "Multi.List": {"Multi.Basic"}, "Multi.Basic": set(), "Multi.Leaf": set()}
    assert imports_itself(graph, "Multi.Basic", "Multi.List")
    assert imports_itself(graph, "Multi.Basic", "Multi")
    assert not imports_itself(graph, "Multi.List", "Multi.Basic")
    assert not imports_itself(graph, "Multi.Basic", "Multi.Leaf")
    assert not imports_itself(graph, "Multi.Basic", "Multi.Basic")
    assert not imports_itself(graph, None, None)

    toml = """
[[lean_lib]]
name = "Loose"

[[lean_exe]]
name = "app"
root = "App"
needs = ["Loose:static"]
"""
    stopped = ("\u2716 [35/55] Building Loose:c.o (with exports)\n"
               "\u2714 [36/55] Ran Loose:static (without exports)\n\u2714 [37/55] Ran App\n")
    build = "\u2139 [48/55] Built App (139ms)\n\u2139 [55/55] Replayed app:exe\n"
    fault = ("no-build", "OTHER", "App", "zan: builds (its trace differs), Lake: Ran")
    assert need_stops(toml, stopped) == {("App", "app")}
    assert excuse([fault], need_stops(toml, stopped), build) == ([], ["App"])
    # No failed need, no need, or a real build that does not build the
    # module or reach the executable: the fault stays.
    other_fail = stopped.replace("Loose:c.o", "Multi.Leaf:c.o")
    assert need_stops(toml, other_fail) == set()
    assert need_stops(toml.replace('needs = ["Loose:static"]', ""), stopped) == set()
    # An import of Loose failed, so Lake stopped Loose, and with it the need.
    by_import = ("\u2716 [13/55] Building Multi.List\n\u2714 [25/55] Ran Loose\n"
                 "\u2714 [28/55] Ran Loose:static (without exports)\n\u2714 [29/55] Ran App\n")
    assert need_stops(toml, by_import, {"Loose": {"Multi.List"}}) == {("App", "app")}
    assert need_stops(toml, by_import, {"Loose": {"Multi.Leaf"}}) == set()
    assert need_stops(toml, by_import.replace("Ran Loose\n", "Replayed Loose\n"), {"Loose": {"Multi.List"}}) == set()
    for real in [build.replace("Built App", "Replayed App"), build.replace("app:exe", "tool:exe")]:
        assert excuse([fault], need_stops(toml, stopped), real) == ([fault], []), real
    plain = (*fault[:3], "zan: builds (its trace differs), Lake: Replayed")
    assert excuse([plain], need_stops(toml, stopped), build) == ([plain], [])
    # The needed library does not compile, so the real build stops there too.
    after = ("after", *fault[1:])
    both = need_stops(toml, stopped)
    assert excuse([fault, after], both, stopped, both) == ([], ["App", "App"])
    assert excuse([fault, after, plain], both, stopped, set()) == ([fault, after, plain], [])
    assert excuse([plain], both, stopped, both) == ([plain], [])

    # A module of Multi failed, so Lake linked no shared library of Multi and
    # did not start Extra.One, which imports another module of Multi.
    plan = {name: [] for name in LISTS} | {"unknown": [], "exact": True}
    plan["builds"] = [{"module": m, "reason": "its trace differs"} for m in ("Extra.One", "Multi.Basic", "Multi.Warn")]
    graph = {"Extra.One": {"Multi.Basic"}, "Multi.Basic": set(), "Multi.Warn": set()}
    stopped = ("\u2139 [1/5] Built Multi.Basic (178ms)\n\u2716 [2/5] Building Multi.Warn (96ms)\n"
               "\u2714 [3/5] Ran Multi:shared\n\u2714 [4/5] Ran Extra.One\n")
    assert broken_shared(stopped) == {"Multi"}
    assert compare(plan, 1, stopped, graph, False)[0] == []
    # It stays a difference when no module of Multi failed, when Lake linked
    # the library, when Extra.One imports nothing of Multi, or when Lake says
    # that nothing failed.
    alone = graph | {"Extra.One": set()}
    for code, log, imports in [(1, stopped.replace("\u2716", "\u2714").replace("Building", "Built"), graph),
                               (1, stopped.replace("Ran Multi:shared", "Built Multi:shared"), graph),
                               (1, stopped, alone), (0, stopped, graph)]:
        assert ("OTHER", "Extra.One") in [f[:2] for f in compare(plan, code, log, imports, False)[0]], (code, log)

    # Lake found a build cycle through Multi.Basic, so it built nothing of it.
    plan["builds"] = [{"module": "Multi.Basic", "reason": "it has no trace"}]
    graph = {"Multi.Basic": set()}
    cycle = ("\u2716 [1/2] Running Multi.Top:c.o (with exports)\nerror: build cycle detected:\n  multi/Extra:shared\n"
             "  multi/+Multi.Basic:presetup\n  multi/+Multi.Basic:c.o.export\n\u2714 [2/2] Ran Multi.Basic\n")
    assert in_cycle(cycle) == {"Multi.Basic"}
    assert compare(plan, 1, cycle, graph, False)[0] == []
    # It stays a difference when the cycle is another one, or when nothing failed.
    for code, log in [(1, cycle.replace("+Multi.Basic", "+Multi.Leaf")), (0, cycle)]:
        assert [f[:2] for f in compare(plan, code, log, graph, False)[0]] == [("OTHER", "Multi.Basic")], (code, log)

    # Nothing imports DepB. Only its shared library needs it, and Multi.Sum,
    # which asks for that library, is in the cycle.
    plan["builds"] = [{"module": "DepB", "reason": "it has no trace"}]
    plan["up_to_date"] = ["DepB.Core"]
    plan["unknown"] = [{"module": m, "reason": "a build cycle", "kind": "cycle"} for m in ("Multi.Sum", "Multi.Top")]
    graph = {"DepB": {"DepB.Core"}, "DepB.Core": set(), "Multi.Sum": {"DepB.Core", "Multi.Top"}, "Multi.Top": {"Multi.Sum"}}
    cycle = ("\u2139 [1/3] Replayed DepB.Core\n\u2716 [2/3] Running Multi.Top\nerror: build cycle detected:\n"
             "  multi/+Multi.Sum:irArts\n  multi/+Multi.Top:importInfo\n  multi/+Multi.Sum:irArts\n")
    assert compare(plan, 1, cycle, graph, False)[0] == []
    # It stays a difference when Lake has a job for the shared library or for
    # the module, when no module of the cycle imports the library, when there
    # is no cycle, or when nothing failed.
    alone = graph | {"Multi.Sum": {"Multi.Top"}}
    for code, log, imports in [(1, f"{cycle}\u2714 [3/3] Ran DepB:shared\n", graph), (1, f"{cycle}\u2714 [3/3] Ran DepB\n", graph),
                               (1, cycle, alone), (1, cycle.replace("build cycle", "bad import"), graph), (0, cycle, graph)]:
        assert ("OTHER", "DepB") in [f[:2] for f in compare(plan, code, log, imports, False)[0]], (code, log)

    # The importer can also be outside of the cycle, and fail at an import of
    # it, directly or through another module.
    graph = {"DepB": {"DepB.Core"}, "DepB.Core": set(), "Multi.Sum": {"Multi.Top"}, "Multi.Top": {"Multi.Sum"},
             "Extra.One": {"Multi.Sum"}, "Extra.Two": {"Extra.One", "DepB.Core"}}
    plan["unknown"] += [{"module": m, "reason": "a build cycle", "kind": "cycle"} for m in ("Extra.One", "Extra.Two")]
    after = (f"{cycle}\u2716 [3/3] Running Extra.One\nerror: Extra/One.lean: bad import 'Multi.Sum'\n"
             "\u2716 [3/3] Running Extra.Two\nerror: Extra/Two.lean: bad import 'Extra.One'\n")
    assert compare(plan, 1, after, graph, False)[0] == []
    # It stays a difference when the importer fails at another import, when it
    # does not fail, or when there is no cycle.
    for log in (after.replace("bad import 'Multi.Sum'", "bad import 'Multi.Leaf'"), after.replace("bad import", "bad header"),
                cycle, after.replace("build cycle", "bad import")):
        assert ("OTHER", "DepB") in [f[:2] for f in compare(plan, 1, log, graph, False)[0]], log

    # zan says that it does not plan the root module of an executable.
    plan["builds"], plan["up_to_date"], plan["unknown"] = [], [], []
    plan["not_planned"] = ["the root module Loose of the executable tool: the library Loose of multi has it too"]
    log = "\u2139 [1/2] Built Loose (204ms)\n"
    assert compare(plan, 0, log, {}, False)[0] == []
    # It stays a difference for a module that zan does not name.
    assert [f[:2] for f in compare(plan, 0, log.replace("Loose", "Own"), {}, False)[0]] == [("OTHER", "Own")]
    # The same for a module that this root imports, also through another one.
    graph = {"Loose": {"Multi.List"}, "Multi.List": {"Multi.Basic"}, "Multi.Basic": set(), "Own": {"Multi.Basic"}}
    log = ("\u2139 [1/4] Replayed Multi.Basic\n\u2139 [2/4] Built Multi.List (175ms)\n"
           "\u2139 [3/4] Built Loose (204ms)\n")
    assert compare(plan, 0, log, graph, False)[0] == []
    # It stays a difference for a module that the root does not import, and if
    # zan says of the module that it is up to date.
    assert [f[:2] for f in compare(plan, 0, f"{log}\u2139 [4/4] Built Own (90ms)\n", graph, False)[0]] == [("OTHER", "Own")]
    says = {"up_to_date": ["Multi.List"]}
    assert [f[:2] for f in compare(plan | says, 0, log, graph, False)[0]] == [("MISSED", "Multi.List")]

    # Lake replayed Loose and put its `.ilean` back from the artifact cache.
    plan = {name: [] for name in LISTS} | {"exact": True, "not_planned": [], "objects": [], "links": []}
    log = ("\u2139 [1/2] Replayed Loose\n"
           "trace: restored artifact from cache to: /p/.lake/build/lib/lean/Loose.ilean\n\u2714 [2/2] Ran Loose:irArts\n")
    says = {"restores": [{"module": "Loose", "reason": "Lake restores it", "job": "replayed"}]}
    assert compare(plan | says, 0, log, {}, True)[0] == []
    assert project(plan | says, 0, log, set()) == ("work", "work")
    # It is a difference if zan says up to date, and Lake did nothing if the
    # line names another file or is not there.
    assert [f[:2] for f in compare(plan | {"up_to_date": ["Loose"]}, 0, log, {}, True)[0]] == [("OTHER", "Loose")]
    assert project(plan, 0, log, set()) == ("nothing", "work")
    for text in (log.replace("lean/Loose", "lean/Own/Loose"), log.replace("trace: restored", "trace: read")):
        assert project(plan | says, 0, text, set()) == ("work", "nothing"), text
    print("self-test: all right")


def main():
    if sys.argv[1:] == ["--self-test"]:
        self_test()
        return 0
    parser = argparse.ArgumentParser()
    parser.add_argument("corpus", choices=("multi", "native", "exe", "gate", "batteries"))
    parser.add_argument("--first", type=int, required=True)
    parser.add_argument("--count", type=int, required=True)
    for name in ("--zan", "--work", "--out", "--lean", "--second"):
        parser.add_argument(name, required=True)
    parser.add_argument("--batteries", default="v4.37.0")
    parser.add_argument("--edits")
    args = parser.parse_args()
    out = pathlib.Path(args.out).resolve()
    out.mkdir(parents=True, exist_ok=True)
    world = World(args)
    world.make()
    results = []
    with open(out / "scripts.jsonl", "w", encoding="utf-8") as lines:
        for seed in range(args.first, args.first + args.count):
            only = [int(i) for i in args.edits.split(",")] if args.edits else None
            logs = out / "logs" / str(seed)
            result = script(world, seed, only, logs)
            kinds = " ".join(e[1] for e in result["edits"])
            print(f"{args.corpus} {seed}: {len(result['faults'])} faults, status {result['status']}, "
                  f"{result['modules']} modules, {result['seconds']} s: {kinds}", flush=True)
            if result["faults"] and only is None:
                keep, best = shrink(world, seed, result, 5 if args.corpus == "batteries" else 12)
                result["short"] = {"edits": keep, "said": best["edits"], "faults": best["faults"][:20]}
                show(best)
                print(f"    again: --first {seed} --count 1 --edits {','.join(map(str, keep))}", flush=True)
            elif result["faults"]:
                show(result)
            elif only is None and seed % 10 and (args.corpus, seed) not in FIXED:
                delete_dir(logs)
            results.append(result)
            lines.write(json.dumps(result) + "\n")
            lines.flush()
    bad = [r for r in results if r["faults"]]
    for case, n in sorted(collections.Counter(r["gate"] for r in results if r["gate"]).items()):
        print(f"gate {case}: {n}")
    print(f"{len(results)} scripts, {len(bad)} with a difference")
    return 1 if bad else 0


if __name__ == "__main__":
    sys.exit(main())
