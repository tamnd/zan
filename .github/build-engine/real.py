"""Compare `ZAN_BUILD_ENGINE=native zan build` with `lake build` on a real
project.

Usage: python -I -X utf8 real.py ZAN PROJECT TAG WORK OUT [--edits N] [--seed N]

PROJECT is one of:

- batteries: the repository of Batteries, with the targets `Batteries` and
  `BatteriesTest`. The default targets also have the executable
  `runLinter`, and the engine gives each build with an executable to Lake.
- aesop: the repository of Aesop, with the target `Aesop`. Lake clones
  Batteries as a Git dependency, and both packages get built.
- mathlib: a new project from `zan new --mathlib`, with the build files of
  Mathlib from `zan cache get`. Its own library `Use` has 12 modules in
  three chains that import parts of Mathlib, a `#eval` and a warning. Only
  the modules of `Use` get built.

TAG is the Lean release, for example v4.37.1. Batteries and Aesop have no tag
v4.37.1, so the script takes their tag v4.37.0 and writes TAG in
`lean-toolchain`. WORK is an empty directory, and OUT gets the table and
the diffs.

The script uses the `lake` of the toolchain, not the proxy of zan. Each
build runs at the same path, WORK/case, from a copy of the same tree:

1. clean: Lake builds the project twice from nothing, then zan builds it
   once. A file that differs between the two Lake builds is "unstable".
   A second zan run must build nothing and change no file.
2. own (Aesop only): the tree of the clean Lake build, without the build
   directory of Aesop. Batteries stays as Lake built or downloaded it.
3. Then N random edits, one at a time. Each edit starts from the tree of
   the last good Lake build. Lake builds the edit in one copy and zan in
   another. An edit that adds an error is not kept for the next edit.

For each build the script compares:

- the exit code of the build,
- each file of `.lake/build` of the root and, for Aesop, of Batteries,
  byte for byte,
- the exit code of `lake build --no-build` after the build,
- for an edit that fails on both sides, the first line of each error that
  Lean gives, after `error: <file>:<line>:<column>:`.

Each `lake` gets `ELAN_TOOLCHAIN`, as zan and elan give it. With it, Lake
can download a build of a dependency from Reservoir.

For the mathlib project, the build files of the packages come from the
cache and are hard links in each copy. The script checks that no build
changes them.

A file that differs fails the build, unless it is unstable. The table lists
each file that differs with its reason, and OUT/diffs has its diff.

The engine must do each build. When zan gives a build to Lake, the build
fails, with the reason that zan gives. The only exception is the clean
build of Aesop: Lake can download a build of Batteries first, and zan uses
no network, so zan gives that build to Lake. A build of the engine that
builds no module also fails when Lake changed files of the build.
"""

import argparse
import collections
import difflib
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

FALLBACK = "Lake does the build, not the engine of zan: "
IMPORT = re.compile(
    r"^((?:public |private |meta )*)import (all )?([\w.«»']+)[ \t]*(?:--[^\r\n]*)?(?=\r?$)", re.MULTILINE
)
# The first line of an error of Lean, as Lake and zan show it.
ERROR = re.compile(r"^error: (?:\./)*(\S+\.lean:\d+:\d+: .*)$", re.MULTILINE)
# The lines of Lake about a download.
DOWNLOAD = re.compile(r"^.*(?:barrel|release|reservoir|download).*$", re.MULTILINE | re.IGNORECASE)
# The `module` keyword after the first comments.
HEADER = re.compile(r"\A((?:\s+|--[^\n]*\n|/-(?!-|!).*?-/)*)module\b[ \t]*\r?\n", re.DOTALL)
START = re.compile(r"\A(?:\s+|--[^\n]*\n|/-(?!-|!).*?-/)*", re.DOTALL)

USE_MODULES = {
    "Use.lean": "import Use.A3\nimport Use.B3\nimport Use.C3\n",
    "Use/A1.lean": "import Mathlib.Algebra.Group.Basic\n\n"
    "theorem Use.a1 {G : Type*} [Group G] (a : G) : a * a⁻¹ = 1 := by simp\n",
    "Use/A2.lean": "import Use.A1\nimport Mathlib.Tactic.Ring\n\n"
    "theorem Use.a2 (a b : ℕ) : (a + b) ^ 2 = a ^ 2 + 2 * a * b + b ^ 2 := by ring\n",
    "Use/A3.lean": "import Use.A2\nimport Mathlib.Tactic.Linarith\n\n"
    "theorem Use.a3 (x y : ℚ) (h : x < y) : x < y + 1 := by linarith\n",
    "Use/A4.lean": "import Use.A3\n\ntheorem Use.a4 (a : ℕ) : (a + 0) ^ 2 = a ^ 2 := by simp\n",
    "Use/B1.lean": "import Mathlib.Data.Nat.Factorial.Basic\n\n"
    "def Use.b1 (n : ℕ) : ℕ := n.factorial\n\n"
    "theorem Use.b1_pos (n : ℕ) : 0 < Use.b1 n := Nat.factorial_pos n\n",
    "Use/B2.lean": "import Use.B1\nimport Mathlib.Order.Basic\n\n"
    "theorem Use.b2 (n : ℕ) : 1 ≤ Use.b1 n := Use.b1_pos n\n\n"
    "theorem Use.unused (h : 1 = 1) : True := trivial\n",
    "Use/B3.lean": "import Use.B2\nimport Use.A2\n\n#eval Use.b1 5\n\ntheorem Use.b3 : 0 < Use.b1 3 := Use.b1_pos 3\n",
    "Use/B4.lean": "import Use.B3\n\ntheorem Use.b4 : 0 < Use.b1 4 := Use.b1_pos 4\n",
    "Use/C1.lean": "import Mathlib.Data.List.Basic\n\n"
    "def Use.c1 (l : List ℕ) : ℕ := l.length + 1\n\n"
    "theorem Use.c1_pos (l : List ℕ) : 0 < Use.c1 l := Nat.succ_pos _\n",
    "Use/C2.lean": "import Use.C1\nimport Mathlib.Logic.Function.Basic\n\n"
    "theorem Use.c2 (p q : Prop) (hp : p) (hq : q) : p ∧ q := ⟨hp, hq⟩\n",
    "Use/C3.lean": "import Use.C2\nimport Use.B4\nimport Use.A4\n\ntheorem Use.c3 : 0 < Use.c1 [] := Use.c1_pos []\n",
}

# The libraries that the builds name, the modules that an edit may change,
# and the packages whose build files the script compares.
# `download` is the reason for which zan may give the clean build to Lake.
PROJECTS = {
    "batteries": {"targets": ["Batteries", "BatteriesTest"], "edit": ("Batteries", "BatteriesTest"),
                  "packages": ["."]},
    "aesop": {"targets": ["Aesop"], "edit": ("Aesop",), "packages": [".", ".lake/packages/batteries"],
              "download": "download)"},
    "mathlib": {"targets": ["Use"], "edit": ("Use",), "packages": ["."]},
}


class Failure(Exception):
    """A build of zan did not match the build of Lake."""


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("zan")
    parser.add_argument("project", choices=sorted(PROJECTS))
    parser.add_argument("tag", choices=["v4.35.0", "v4.36.0", "v4.37.0", "v4.37.1", "v4.38.0-rc2"])
    parser.add_argument("work")
    parser.add_argument("out")
    parser.add_argument("--edits", type=int, default=20)
    parser.add_argument("--seed", type=int, default=20261225)
    args = parser.parse_args()
    zan = pathlib.Path(args.zan).resolve()
    work, out = pathlib.Path(args.work).resolve(), pathlib.Path(args.out).resolve()
    work.mkdir(parents=True, exist_ok=True)
    out.mkdir(parents=True, exist_ok=True)
    spec = PROJECTS[args.project]
    ctx = {
        "zan": zan,
        "spec": spec,
        "mathlib": args.project == "mathlib",
        "case": work / "case",
        "base": work / "base",
        "next": work / "next",
        "diffs": out / "diffs",
        "tag": args.tag,
    }

    make(ctx, args.project, args.tag)
    ctx["lake"] = pathlib.Path(run([zan, "toolchain", "which", "lake"], cwd=ctx["base"]).stdout.strip())
    ctx["frozen"] = package_files(ctx["base"]) if ctx["mathlib"] else {}

    rows = []
    unstable = set()
    row = {"case": "clean", "edit": "a build from nothing"}
    try:
        clean(ctx, unstable, row)
        row["result"] = "pass"
    except Failure as e:
        row["result"] = f"FAIL: {e}"
    print(row, flush=True)
    rows.append(row)

    if "lake-tree" in row:
        replace(row.pop("lake-tree"), ctx["base"])
    if args.project == "aesop":
        row = {"case": "own", "edit": "Aesop from nothing, Batteries as Lake left it"}
        try:
            own(ctx, unstable, row)
            row["result"] = "pass"
        except Failure as e:
            row["result"] = f"FAIL: {e}"
        print(row, flush=True)
        rows.append(row)
    for index in range(1, args.edits + 1):
        r = random.Random(args.seed * 1000 + index)
        row = {"case": str(index)}
        try:
            edit_step(ctx, r, unstable, row)
            row["result"] = "pass"
        except Failure as e:
            row["result"] = f"FAIL: {e}"
        print({k: v for k, v in row.items() if k != "lake-tree"}, flush=True)
        if row.get("keep") and "lake-tree" in row:
            replace(row["lake-tree"], ctx["base"])
        elif "lake-tree" in row:
            remove(row["lake-tree"])
        row.pop("lake-tree", None)
        rows.append(row)

    write_table(out, args, rows, sorted(unstable))
    failed = [row for row in rows if row["result"] != "pass"]
    if failed:
        sys.exit(f"{len(failed)} of {len(rows)} builds failed")
    if ctx["mathlib"] and not mathlib_edits(rows):
        sys.exit("the engine built no edit of a module that imports Mathlib")


def run(args, cwd=None, env=None, check=True, timeout=3600):
    """Run a command. With `check`, stop the script if it fails."""
    done = subprocess.run(
        [str(arg) for arg in args], check=False, cwd=cwd, env=env, capture_output=True, encoding="utf-8",
        errors="replace", timeout=timeout,
    )
    if check and done.returncode != 0:
        sys.exit(f"{args} failed with {done.returncode}:\n{done.stdout[-4000:]}\n{done.stderr[-4000:]}")
    return done


def lake_env(tag):
    env = dict(os.environ)
    env.pop("ZAN_BUILD_ENGINE", None)
    env["ELAN_TOOLCHAIN"] = f"leanprover/lean4:{tag}"
    return env


def zan_env(tag):
    env = lake_env(tag)
    env["ZAN_BUILD_ENGINE"] = "native"
    return env


def make(ctx, project, tag):
    """Make the project in `base`, with its packages but no build."""
    zan, base = ctx["zan"], ctx["base"]
    remove(base)
    base.parent.mkdir(parents=True, exist_ok=True)
    if project == "mathlib":
        # The library of the project gets the name of its directory.
        new = base.parent / "new"
        remove(new)
        new.mkdir()
        run([zan, "new", "use", f"--mathlib={tag}", "--no-artifacts"], cwd=new)
        os.rename(new / "use", base)
        new.rmdir()
        if (base / "lean-toolchain").read_text().strip() != f"leanprover/lean4:{tag}":
            sys.exit(f"the toolchain of the new project is not {tag}")
        for path in (base / "Use").glob("*.lean"):
            path.unlink()
        for name, text in USE_MODULES.items():
            write(base / name, text)
        done = run([zan, "cache", "get"], cwd=base)
        if "the cache server does not have" in done.stdout + done.stderr:
            sys.exit(f"the cache of Mathlib {tag} is not complete")
        return
    upstream = "v4.37.0" if tag == "v4.37.1" else tag
    run(["git", "clone", "-q", "--depth", "1", "--branch", upstream,
         f"https://github.com/leanprover-community/{project}", base])
    write(base / "lean-toolchain", f"leanprover/lean4:{tag}\n")
    run([zan, "toolchain", "install", f"leanprover/lean4:{tag}"], cwd=base)
    lake = run([zan, "toolchain", "which", "lake"], cwd=base).stdout.strip()
    manifest = (base / "lake-manifest.json").read_bytes()
    # Lake clones the packages of the manifest when it loads the workspace.
    run([lake, "env", "lean", "--version"], cwd=base, env=lake_env(tag))
    if (base / "lake-manifest.json").read_bytes() != manifest:
        sys.exit("Lake changed lake-manifest.json")
    for package in json.loads(manifest)["packages"]:
        if not (base / ".lake" / "packages" / package["name"]).is_dir():
            sys.exit(f"Lake did not clone the package {package['name']}")
    if (base / ".lake" / "build").exists():
        sys.exit("Lake built something before the first build")


def write(path, text):
    path.parent.mkdir(parents=True, exist_ok=True)
    with open(path, "w", encoding="utf-8", newline="\n") as file:
        file.write(text)


def remove(path):
    if path.exists():
        shutil.rmtree(path, onerror=remove_read_only if os.name == "nt" else None)


def remove_read_only(function, path, _):
    """Git makes its object files read-only, and Windows then refuses to
    remove them."""
    os.chmod(path, stat.S_IWRITE)
    function(path)


def replace(src, dst):
    remove(dst)
    # Windows refuses for a moment if a program still has a file open.
    for wait in (1, 5, 20):
        try:
            os.rename(src, dst)
            return
        except PermissionError:
            if os.name != "nt":
                raise
            time.sleep(wait)
    os.rename(src, dst)


def fresh(ctx):
    """Copy `base` to `case`. For the mathlib project, the packages are
    hard links: no build writes them, and the script checks that."""
    base, case = ctx["base"], ctx["case"]
    remove(case)
    if not ctx["mathlib"]:
        shutil.copytree(base, case, symlinks=True)
        return
    packages = pathlib.Path(".lake") / "packages"
    shutil.copytree(base, case, symlinks=True, ignore=lambda d, _: ["packages"] if pathlib.Path(d) == base / ".lake" else [])
    shutil.copytree(base / packages, case / packages, symlinks=True, copy_function=os.link)


def package_files(tree):
    """The size and time of each build file of the packages."""
    files = {}
    root = tree / ".lake" / "packages"
    for path in sorted(root.glob("*/.lake/build/**/*")):
        if path.is_file():
            st = path.stat()
            files[path.relative_to(root).as_posix()] = (st.st_size, st.st_mtime_ns)
    return files


def build_bytes(ctx, tree):
    files = {}
    for package in ctx["spec"]["packages"]:
        root = tree / package / ".lake" / "build"
        for path in sorted(root.rglob("*")):
            if path.is_file():
                files[f"{package}/{path.relative_to(root).as_posix()}"] = path.read_bytes()
    return files


def side(ctx, edit, use_zan):
    """Build a fresh copy of `base`, after `edit` if there is one."""
    fresh(ctx)
    case = ctx["case"]
    what = edit(case) if edit else None
    before = digests(build_bytes(ctx, case))
    targets = ctx["spec"]["targets"]
    tag = ctx["tag"]
    if use_zan:
        done = run([ctx["zan"], "build", *targets], cwd=case, env=zan_env(tag), check=False)
    else:
        done = run([ctx["lake"], "build", *targets], cwd=case, env=lake_env(tag), check=False)
    log = done.stdout + done.stderr
    no_build = run([ctx["lake"], "build", "--no-build", *targets], cwd=case, env=lake_env(tag), check=False)
    result = {
        "edit": what,
        "code": done.returncode,
        "no-build": no_build.returncode,
        "log": log,
        "bytes": build_bytes(ctx, case),
        "changed": None,
        "fallback": next((line.split(FALLBACK, 1)[1] for line in log.splitlines() if FALLBACK in line), None),
        "counts": counts(log),
        "errors": errors(log),
        "downloads": DOWNLOAD.findall(log),
    }
    result["changed"] = digests(result["bytes"]) != before
    now = package_files(case) if ctx["mathlib"] else {}
    if now != ctx["frozen"]:
        changed = sorted(p for p in set(ctx["frozen"]) | set(now) if ctx["frozen"].get(p) != now.get(p))
        raise Failure(f"{'zan' if use_zan else 'Lake'} changed build files of the packages: {changed[:20]}")
    return result


def digests(files):
    return {path: hashlib.blake2b(data).digest() for path, data in files.items()}


def counts(log):
    """The numbers of the last line of a build of the engine."""
    marker = "zan built "
    for line in log.splitlines():
        if marker in line:
            words = line.split(marker, 1)[1].split()
            return int(words[0]), int(words[3])
    return None


def errors(log):
    """The first line of each error of Lean, in order."""
    return sorted(set(ERROR.findall(log)))


def who(result):
    if result["fallback"] is not None:
        return f"Lake: {result['fallback']}"
    if result["counts"] is None:
        return "engine: the build failed" if result["code"] != 0 else "unknown"
    built, up = result["counts"]
    return f"engine: {built} built, {up} up to date"


def clean(ctx, unstable, row):
    lake_side = side(ctx, None, use_zan=False)
    lake_tree = ctx["next"]
    replace(ctx["case"], lake_tree)
    row["lake-tree"] = lake_tree
    again = side(ctx, None, use_zan=False)
    if set(again["bytes"]) != set(lake_side["bytes"]):
        raise Failure("two clean Lake builds have other files")
    unstable.update(p for p in again["bytes"] if again["bytes"][p] != lake_side["bytes"][p])
    zan_side = side(ctx, None, use_zan=True)
    row["download"] = downloads(lake_side, zan_side)
    check(ctx, "clean", lake_side, zan_side, unstable, row, ctx["spec"].get("download"))
    if lake_side["code"] != 0:
        raise Failure(f"the clean Lake build failed:\n{lake_side['log'][-4000:]}")
    if zan_side["fallback"] is None:
        before = build_bytes(ctx, ctx["case"])
        done = run([ctx["zan"], "build", *ctx["spec"]["targets"]], cwd=ctx["case"], env=zan_env(ctx["tag"]),
                   check=False)
        log = done.stdout + done.stderr
        if done.returncode != 0 or (counts(log) or (None,))[0] != 0 or FALLBACK in log:
            raise Failure(f"the second zan build did work:\n{log[-4000:]}")
        if build_bytes(ctx, ctx["case"]) != before:
            raise Failure("the second zan build changed files")


def downloads(lake_side, zan_side):
    """What Lake said about a download, in each build."""
    parts = []
    for name, result in (("Lake", lake_side), ("zan", zan_side)):
        lines = result["downloads"]
        parts.append(f"{name}: {lines[0].strip()[:200]}" if lines else f"{name}: none")
    return "; ".join(parts)


def own(ctx, unstable, row):
    """Build Aesop from nothing, with the build of Batteries that the clean
    Lake build left. The plan has no download, so the engine must build."""

    def edit(case):
        remove(case / ".lake" / "build")
        if not (case / ".lake" / "packages" / "batteries" / ".lake" / "build").is_dir():
            raise Failure("the clean Lake build left no build of Batteries")
        return row["edit"]

    lake_side = side(ctx, edit, use_zan=False)
    zan_side = side(ctx, edit, use_zan=True)
    row["download"] = downloads(lake_side, zan_side)
    check(ctx, "own", lake_side, zan_side, unstable, row)
    if lake_side["code"] != 0:
        raise Failure(f"the Lake build failed:\n{lake_side['log'][-4000:]}")


def edit_step(ctx, r, unstable, row):
    state = r.getstate()

    def edit(case):
        r.setstate(state)
        return Editor(case, ctx["spec"]["edit"]).apply(r)

    lake_side = side(ctx, edit, use_zan=False)
    row["edit"] = lake_side["edit"]
    row["lake-tree"] = ctx["next"]
    replace(ctx["case"], ctx["next"])
    zan_side = side(ctx, edit, use_zan=True)
    if zan_side["edit"] != lake_side["edit"]:
        raise Failure(f"the edit is not the same: {lake_side['edit']} and {zan_side['edit']}")
    row["keep"] = lake_side["code"] == 0
    check(ctx, row["case"], lake_side, zan_side, unstable, row)


def check(ctx, name, lake_side, zan_side, unstable, row, download=None):
    """Compare the two builds. `download` is the end of the reason for which
    zan may give the build to Lake."""
    row["codes"] = f"{lake_side['code']}/{zan_side['code']}"
    row["no-build"] = f"{lake_side['no-build']}/{zan_side['no-build']}"
    row["zan"] = who(zan_side)
    if zan_side["fallback"] is None and zan_side["counts"] is not None:
        row["built"] = zan_side["counts"][0]
    row["fallback"] = zan_side["fallback"]
    row["files"] = len(lake_side["bytes"])
    if zan_side["code"] == 0 and zan_side["counts"] is None and zan_side["fallback"] is None:
        raise Failure(f"the log of zan has no result line:\n{zan_side['log'][-4000:]}")
    for key in ("code", "no-build"):
        if lake_side[key] != zan_side[key]:
            raise Failure(f"{key}: Lake {lake_side[key]}, zan {zan_side[key]}:\n{zan_side['log'][-4000:]}")
    compare(ctx, (lake_side["bytes"], zan_side["bytes"]), unstable, ctx["diffs"] / name, row)
    fallback = zan_side["fallback"]
    if fallback is not None and not (download and fallback.endswith(download)):
        raise Failure(f"the engine must do this build, but zan gave it to Lake: {fallback}")
    if fallback is None and zan_side["counts"] is not None and zan_side["counts"][0] == 0 and lake_side["changed"]:
        raise Failure("the engine built no module, but Lake changed files of the build")
    if lake_side["code"] != 0:
        row["errors"] = "same" if lake_side["errors"] == zan_side["errors"] else "other"
    if fallback is None and lake_side["code"] != 0 and lake_side["errors"] != zan_side["errors"]:
        raise Failure(f"other errors: Lake {lake_side['errors'][:5]}, zan {zan_side['errors'][:5]}")


def compare(ctx, pair, unstable, diffs, row):
    lake_files, zan_files = pair
    if set(lake_files) != set(zan_files):
        only_lake = sorted(set(lake_files) - set(zan_files))
        only_zan = sorted(set(zan_files) - set(lake_files))
        raise Failure(f"other files: only Lake {only_lake[:20]}, only zan {only_zan[:20]}")
    differ = [p for p in sorted(lake_files) if lake_files[p] != zan_files[p]]
    notes = []
    for path in differ:
        diff = write_diff(diffs, path, lake_files[path], zan_files[path])
        print(f"{path} differs:\n{diff[:4000]}", flush=True)
        reason = "differs between two clean Lake builds too" if path in unstable else "only zan"
        notes.append(f"{path} ({reason})")
    row["differ"] = "; ".join(notes)
    bad = [p for p in differ if p not in unstable]
    if bad:
        raise Failure(f"files differ: {bad[:20]}, see the diffs")


def write_diff(diffs, path, old, new):
    """Write the diff of a file of Lake (`old`) and of zan (`new`)."""
    try:
        lines = difflib.unified_diff(
            old.decode().splitlines(keepends=True),
            new.decode().splitlines(keepends=True),
            fromfile=f"lake/{path}",
            tofile=f"zan/{path}",
        )
        text = "".join(lines)
    except UnicodeDecodeError:
        first = next((i for i, (a, b) in enumerate(zip(old, new)) if a != b), min(len(old), len(new)))
        text = f"binary: {len(old)} bytes from Lake, {len(new)} from zan, first difference at byte {first}\n"
    file = diffs / (path.replace("/", "__") + ".diff")
    file.parent.mkdir(parents=True, exist_ok=True)
    file.write_text(text)
    return text


class Editor:
    """One random edit of the modules of the root package. The same random
    state on the same tree gives the same edit."""

    def __init__(self, root, tops):
        self.root, self.tops = root, tops

    def modules(self):
        out = {}
        for top in self.tops:
            for path in [self.root / f"{top}.lean", *sorted((self.root / top).rglob("*.lean"))]:
                if path.is_file():
                    out[".".join(path.relative_to(self.root).with_suffix("").parts)] = path
        return out

    def graph(self):
        return {m: {i[2] for i in IMPORT.findall(read(p))} for m, p in self.modules().items()}

    def pick(self, r, graph, up):
        """A module that few modules import, so that a build stays short."""
        mods = sorted(graph)
        few = [m for m in mods if len(up[m]) <= 12]
        return r.choice(few or mods)

    def apply(self, r):
        graph = self.graph()
        up = importers(graph)
        kind = r.choices(["body", "comment", "import", "new", "error"], weights=[4, 2, 2, 2, 1])[0]
        m = self.pick(r, graph, up)
        path = self.modules()[m]
        text = read(path)
        n = r.randrange(10**9)
        if kind == "body":
            if r.random() < 0.5:
                text = ensure_newline(text) + f"private theorem zanP{n} : True := trivial\n"
            else:
                text = ensure_newline(text) + f"/-- A test. -/\ntheorem zanT{n} : True := trivial\n"
            what = f"a theorem at the end of {m}"
        elif kind == "comment":
            if r.random() < 0.5:
                text = f"-- zan {n}\n" + text
                what = f"a comment at the top of {m}"
            else:
                text = ensure_newline(text) + f"\n-- zan {n}\n"
                what = f"a comment at the end of {m}"
        elif kind == "import":
            module = bool(HEADER.match(text))
            # Not a module that imports `m`, so no cycle. Not a test module,
            # because two test modules can declare the same name.
            others = [
                o for o in sorted(graph)
                if o != m and o not in up[m] and o not in graph[m] and "Test" not in o.split(".")[0]
                and bool(HEADER.match(read(self.modules()[o]))) == module
            ]
            if not others:
                kind, text = "body", ensure_newline(text) + f"private theorem zanP{n} : True := trivial\n"
                what = f"a theorem at the end of {m}"
            else:
                other = r.choice(others)
                text = add_import(text, f"import {other}\n")
                what = f"import {other} in {m}"
        elif kind == "new":
            module = bool(HEADER.match(text))
            top = m.split(".")[0]
            name = f"{top}.ZanNew{n}"
            body = f"module\n\npublic def zanNew{n} : Nat := {n % 1000}\n" if module else f"def zanNew{n} : Nat := {n % 1000}\n"
            write(self.root / top / f"ZanNew{n}.lean", body)
            text = add_import(text, f"import {name}\n")
            what = f"a new module {name}, imported by {m}"
        else:
            text = ensure_newline(text) + f"theorem zanBad{n} : False := trivial\n"
            what = f"an error in {m}"
        write_keep(path, text)
        # The mathlib job must show that the engine builds a module that
        # imports Mathlib itself, not only through other modules.
        if any(i.split(".")[0] == "Mathlib" for i in graph[m]):
            what += f"; {m} imports Mathlib"
        return what


def read(path):
    """The text with its line ends, which are CRLF in a clone on Windows."""
    with open(path, encoding="utf-8", newline="") as file:
        return file.read()


def write_keep(path, text):
    """Write `text` and keep CRLF line ends if the file has them."""
    with open(path, "w", encoding="utf-8", newline="") as file:
        file.write(text)


def ensure_newline(text):
    return text if text.endswith("\n") or not text else text + "\n"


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
    direct = collections.defaultdict(set)
    for m, imports in graph.items():
        for i in imports:
            direct[i].add(m)
    out = {}
    for m in graph:
        seen, todo = set(), [m]
        while todo:
            for n in direct.get(todo.pop(), ()):
                if n not in seen:
                    seen.add(n)
                    todo.append(n)
        out[m] = seen
    return out


def mathlib_edits(rows):
    """The edits of a module that imports Mathlib that the engine built
    with no error."""
    return [
        row for row in rows
        if "imports Mathlib" in row.get("edit", "") and row.get("codes") == "0/0"
        and str(row.get("zan", "")).startswith("engine") and row["result"] == "pass"
    ]


def write_table(out, args, rows, unstable):
    fallbacks = collections.Counter(row["fallback"] for row in rows if row.get("fallback"))
    engine = sum(1 for row in rows if str(row.get("zan", "")).startswith("engine"))
    lines = [
        f"## {args.project} with Lean {args.tag} ({sys.platform})",
        "",
        f"Targets: {', '.join(PROJECTS[args.project]['targets'])}. Seed {args.seed}.",
        f"{len(unstable)} files differ between two clean Lake builds"
        + (f": {', '.join(unstable)}." if unstable else "."),
        f"The engine did {engine} of {len(rows)} builds. zan gave {sum(fallbacks.values())} to Lake.",
    ]
    if args.project == "mathlib":
        lines.append(f"The engine built {len(mathlib_edits(rows))} edits of a module that imports Mathlib.")
    edits = [row for row in rows if row["case"].isdigit()]
    lines.append(
        f"Over the {len(edits)} edits, the engine built {sum(row.get('built', 0) for row in edits)} modules,"
        f" and zan gave {sum(1 for row in edits if row.get('fallback'))} edits to Lake."
    )
    if fallbacks:
        lines += ["", "| Reason that zan gave | Builds |", "|---|---|"]
        lines += [f"| {reason} | {n} |" for reason, n in fallbacks.most_common()]
    lines += [
        "",
        (
            "| Build | Edit | Exit codes (Lake/zan) | --no-build after (Lake/zan) | zan | Files compared"
            " | Files that differ | Errors | Result |"
        ),
        "|---|---|---|---|---|---|---|---|---|",
    ]
    for row in rows:
        lines.append(
            f"| {row['case']} | {row.get('edit', '')} | {row.get('codes', '')} | {row.get('no-build', '')}"
            f" | {row.get('zan', '')} | {row.get('files', '')} | {row.get('differ', '') or 'none'}"
            f" | {row.get('errors', '')} | {row['result'][:300]} |"
        )
    downloads = [f"{row['case']}: {row['download']}" for row in rows if row.get("download")]
    if downloads:
        lines += ["", "What Lake said about a download: " + ". ".join(downloads) + "."]
    (out / "table.md").write_text("\n".join(lines) + "\n")
    (out / "rows.json").write_text(json.dumps(rows, indent=1) + "\n")
    print((out / "table.md").read_text())


if __name__ == "__main__":
    main()
