"""Compare the files of `ZAN_BUILD_ENGINE=native zan build` with the files of
a real `lake build`.

Usage: python -I -X utf8 run.py ZAN TAG WORK OUT

ZAN is a zan binary and TAG is a Lean release, for example v4.37.1. WORK is
an empty directory for the projects, and OUT gets the table of the results.

The project `w` has the path dependency `../dep`, modules of the module
system and plain modules, a library with `platformIndependent`, a file with
CRLF line ends, `leanOptions`, `moreLeanArgs` and `weakLeanArgs`. Each case
starts from a fresh copy of the project at the same path, once for Lake and
once for zan, and then compares:

- the exit code of the build,
- each file in `.lake/build` of `w` and of `dep`, byte for byte,
- the exit code of `lake build --no-build` after the build.

The cases:

- clean: a build from nothing. A second run of zan must build nothing and
  change no file. The Lake side runs twice. The `LEAN_PATH` in the trace of
  `W.A` must name the library directory of `dep` first, then the one of
  `w`, as Lake gives them.
- edit: Lake builds, then a module in the middle of a chain changes. zan
  must build some modules and find the others up to date.
- error: a module does not compile. Its importers are not built, and the
  other modules are.
- package not required: the `require` of a package is in a condition of
  `lakefile.lean` that is false, and the manifest still has its entry. Lake
  does not load the package, so it must not be in `LEAN_PATH`.
- warning: a module logs a warning. After the build, `lake build --wfail`
  must give the same exit code on both trees.

The project `exe` has the same package `dep`, a library, and two
executables, one with `supportInterpreter` and arguments for `clang` and the
linker. Its cases are clean, edit and error as above, and:

- C warning: `clang` warns about a `.c` file, so the warning is in a trace.
- C error: `clang` rejects the `.c` file of a module. The executable that
  imports it is not linked, and the other one is.
- link error: a symbol of one executable does not exist.

For the error case, the root module of one executable does not compile. The
cache of zan for object files is off, because its traces have no log.

In each case zan must do the build itself: the note that Lake does the
build is a failure.

The case "stale plan" is the other way round. The project gets the library
`Pre` with `precompileModules`, which only Lake can build, and the script
holds the build lock of zan. zan plans, then waits for the lock. While it
waits, `W.D` gets `import Pre`. When the script frees the lock, zan must
plan again, say that Lake does the build because of `Pre`, and Lake must
build it all: the exit code is 0 and `lake build --no-build` finds nothing
to build.

The case "auto" runs zan with `--engine auto`. zan must build the project
from nothing and after a change, answer "Up to date" when there is nothing
to do, and give a library with `precompileModules` to Lake with no note. With
`--verbose` there is a note.

Each file that differs is in the table with its reason, and its diff is in
OUT/diffs. A file that also differs between the two clean Lake builds does
not fail the case, but the table lists it with that reason. Each other
difference fails the case.

Then the project `slow` has modules that take about two seconds each. Each
kill round starts zan with the engine in its own process group and sends
SIGKILL to the group when a given number of modules is built. Then a real
`lake build` (or zan with the engine, in the last round) must finish, `lake
build --no-build` must find nothing to build, and each file must be the same
as after a clean Lake build.

On Windows, only the cases of the projects `w` and `exe` and "auto" run. The other
cases use locks and signals of Unix.
"""

import difflib
import hashlib
import json
import os
import pathlib
import random
import re
import shutil
import signal
import subprocess
import sys
import time

WINDOWS = os.name == "nt"
if not WINDOWS:
    import fcntl

FALLBACK = "Lake does the build"
SLOW_MODULES = 12
SLOW_CHAINS = 3
SECONDS_PER_MODULE = 2.0


class Failure(Exception):
    """A case did not pass."""


def main():
    zan = pathlib.Path(sys.argv[1]).resolve()
    tag = sys.argv[2]
    work, out = (pathlib.Path(arg).resolve() for arg in sys.argv[3:5])
    out.mkdir(parents=True, exist_ok=True)
    work.mkdir(parents=True, exist_ok=True)
    random.seed(20261224)
    toolchain = f"leanprover/lean4:{tag}"
    run([zan, "toolchain", "install", toolchain])

    src = work / "src"
    write_main(src, toolchain)
    lean = which(zan, src / "w", "lean")
    lake = which(zan, src / "w", "lake")
    manifest(lake, src / "w")
    exe_src = work / "src-exe"
    write_exe(exe_src, toolchain)
    manifest(lake, exe_src / "w")

    rows = []
    unstable = set()
    diffs = out / "diffs"
    cases = [(src, "", case) for case in CASES] + [(exe_src, "exe: ", case) for case in EXE_CASES]
    for project, prefix, case in cases:
        row = {"case": prefix + case[0]}
        # The files of the two projects have the same names.
        known = {path for start, path in unstable if start == prefix}
        where = (known, diffs / row["case"].replace(": ", "-"))
        try:
            compare_case(zan, lake, project, work / "case", case, where, row)
            row["result"] = "pass"
        except Failure as e:
            row["result"] = f"FAIL: {e}"
        unstable.update((prefix, path) for path in known)
        print(row, flush=True)
        rows.append(row)
    for name, check in [("auto", auto), ("no manifest", no_manifest)] + ([] if WINDOWS else [("stale plan", stale_plan)]):
        row = {"case": name}
        try:
            check(zan, lake, src, work / "case", row)
            row["result"] = "pass"
        except Failure as e:
            row["result"] = f"FAIL: {e}"
        print(row, flush=True)
        rows.append(row)
    if WINDOWS:
        finish(out, tag, rows, [], unstable, None)
        return

    slow_src = work / "src-slow"
    loops = calibrate(lean, work / "calibrate")
    write_slow(slow_src, toolchain, loops)
    manifest(lake, slow_src)
    slow = work / "slow"
    fresh(slow_src, slow)
    run([lake, "build", "Slow"], cwd=slow, env=lake_env())
    clean = build_files(slow, ["."])
    clean_bytes = build_bytes(slow, ["."])
    kills = []
    for target, after in [(2, "lake"), (5, "lake"), (8, "lake"), (6, "zan")]:
        row = {"case": f"kill after {target}, then {after}"}
        try:
            kill_round(zan, lake, slow_src, slow, (target, after), (clean, clean_bytes, diffs), row)
            row["result"] = "pass"
        except Failure as e:
            row["result"] = f"FAIL: {e}"
        print(row, flush=True)
        kills.append(row)
    finish(out, tag, rows, kills, unstable, loops)
    if sum(1 for row in kills if row.get("running", 0) > 0) * 2 < len(kills):
        sys.exit("zan was running lean in less than half of the kill rounds")


def finish(out, tag, rows, kills, unstable, loops):
    """Write the table, and stop with an error if a case failed."""
    names = sorted(prefix + path for prefix, path in unstable)
    write_table(out / "table.md", tag, rows + kills, names, loops)
    failed = [row for row in rows + kills if row["result"] != "pass"]
    if failed:
        sys.exit(f"{len(failed)} of {len(rows) + len(kills)} cases failed")


def run(args, cwd=None, env=None, check=True):
    """Run a command. With `check`, stop the script if it fails."""
    done = subprocess.run(
        [str(arg) for arg in args], cwd=cwd, env=env, capture_output=True, text=True, timeout=1800
    )
    if check and done.returncode != 0:
        sys.exit(f"{args} failed with {done.returncode}:\n{done.stdout}\n{done.stderr}")
    return done


def lake_env():
    env = dict(os.environ)
    env.pop("ZAN_BUILD_ENGINE", None)
    return env


def zan_env():
    env = lake_env()
    env["ZAN_BUILD_ENGINE"] = "native"
    env["ZAN_OBJECT_CACHE"] = "0"
    return env


def which(zan, project, tool):
    path = run([zan, "toolchain", "which", tool], cwd=project).stdout.strip()
    return pathlib.Path(path)


def manifest(lake, project):
    """Write `lake-manifest.json`. The engine gives a project with a
    `require` and no manifest to Lake."""
    run([lake, "update"], cwd=project, env=lake_env())
    if not (project / "lake-manifest.json").is_file():
        sys.exit(f"lake update wrote no manifest in {project}")
    if (project / ".lake").exists():
        shutil.rmtree(project / ".lake")


def write(path, text, newline="\n"):
    path.parent.mkdir(parents=True, exist_ok=True)
    with open(path, "w", newline=newline) as file:
        file.write(text)


W_LAKEFILE = """name = "w"
defaultTargets = ["W", "Plain", "Crlf"]
moreLeanArgs = ["-DmaxHeartbeats=400000"]
weakLeanArgs = ["-DmaxRecDepth=600"]

[leanOptions]
autoImplicit = false
linter.missingDocs = false
maxSynthPendingDepth = 3

[[require]]
name = "dep"
path = "../dep"

[[lean_lib]]
name = "W"

[[lean_lib]]
name = "Plain"
platformIndependent = true

[[lean_lib]]
name = "Crlf"
moreLeanArgs = ["-DmaxRecDepth=700"]
"""

W_MODULES = {
    "W.lean": "module\n\npublic import W.C\nimport W.B\n",
    "W/A.lean": "module\n\npublic import Dep\n\npublic def a : Nat := depVal + 1\n",
    "W/B.lean": "module\n\npublic import W.A\nmeta import W.A\n\npublic def b : Nat := a + 1\ndef bPriv : Nat := 2\n",
    "W/C.lean": "module\n\nimport all W.B\n\npublic def c : Nat := bPriv + b\n",
    "W/D.lean": "import W.A\n\ndef d : Nat := a + 5\n",
    "W/E.lean": "import W.D\nimport W.C\nimport W.«E-2»\n\ndef e : Nat := d + c + e2\n",
    "W/E-2.lean": "module\n\npublic import W.A\n\npublic def e2 : Nat := a + 2\n",
    "Plain.lean": "import W.E\n\ndef plain : Nat := e\n",
}


EXE_LAKEFILE = """name = "w"
defaultTargets = ["W", "hello-w", "tool"]
moreLeancArgs = ["-DOF_THE_PACKAGE"]

[[require]]
name = "dep"
path = "../dep"

[[lean_lib]]
name = "W"

[[lean_exe]]
name = "hello-w"
root = "Main"

[[lean_exe]]
name = "tool"
root = "Tool"
supportInterpreter = true
moreLeancArgs = ["-DOF_THE_TOOL"]
weakLeancArgs = ["-DWEAK=1"]
moreLinkArgs = ["-L/the tool"]
weakLinkArgs = ["-L/weak"]
"""

EXE_MODULES = {
    "W.lean": "import W.B\n",
    "W/A.lean": "module\n\npublic import Dep\n\npublic def a : Nat := depVal + 1\n",
    "W/B.lean": "import W.A\n\ndef b : Nat := a + 1\n",
    "W/C.lean": "import W.A\n\ndef c : Nat := a + 5\n",
    "W/2.lean": "import W.A\n\ndef two : Nat := a + 2\n",
    "Main.lean": 'import W.B\nimport W.«2»\n\ndef main : IO Unit := IO.println s!"{b + two}"\n',
    "Tool.lean": 'import W.C\n\ndef main (args : List String) : IO Unit := IO.println s!"{args} {c}"\n',
}


CONDITION_LAKEFILE = """import Lake
open Lake DSL

package w

require dep from "../dep"

meta if get_config? extra = some "on" then
require extra from "../extra"

@[default_target]
lean_lib W
"""


def write_dep(dir, toolchain):
    write(dir / "lakefile.toml", 'name = "dep"\n\n[[lean_lib]]\nname = "Dep"\n')
    write(dir / "Dep.lean", "module\n\npublic def depVal : Nat := 3\n")
    write(dir / "lean-toolchain", toolchain + "\n")


def write_exe(dir, toolchain):
    if dir.exists():
        shutil.rmtree(dir)
    write_dep(dir / "dep", toolchain)
    w = dir / "w"
    write(w / "lean-toolchain", toolchain + "\n")
    write(w / "lakefile.toml", EXE_LAKEFILE)
    for name, text in EXE_MODULES.items():
        write(w / name, text)


def write_main(dir, toolchain):
    if dir.exists():
        shutil.rmtree(dir)
    write_dep(dir / "dep", toolchain)
    w = dir / "w"
    write(w / "lean-toolchain", toolchain + "\n")
    write(w / "lakefile.toml", W_LAKEFILE)
    for name, text in W_MODULES.items():
        write(w / name, text)
    write(w / "Crlf.lean", "module\n\npublic import W.A\n\npublic def crlf : Nat := a + 2\n", "\r\n")


def edit_b(case):
    path = case / "w" / "W" / "B.lean"
    path.write_text(path.read_text().replace("a + 1", "a + 2"))


def error_d(case):
    (case / "w" / "W" / "D.lean").write_text('import W.A\n\ndef d : Nat := "five"\n')


def warn_d(case):
    path = case / "w" / "W" / "D.lean"
    path.write_text(path.read_text() + "\ntheorem warnMe : True := by sorry\n")


def error_main(case):
    (case / "w" / "Main.lean").write_text('def main : IO Unit := "text"\n')


def condition(case):
    w = case / "w"
    (w / "lakefile.toml").unlink()
    write(w / "lakefile.lean", CONDITION_LAKEFILE)
    write(case / "extra" / "lakefile.toml", 'name = "extra"\n\n[[lean_lib]]\nname = "Extra"\n')
    write(case / "extra" / "Extra.lean", "def extra : Nat := 1\n")
    path = w / "lake-manifest.json"
    manifest = json.loads(path.read_text())
    [dep] = manifest["packages"]
    manifest["packages"].append(dep | {"name": "extra", "dir": "../extra"})
    write(path, json.dumps(manifest, indent=1) + "\n")


def extern(case, attribute):
    """Give `W.C`, which only `tool` needs, a function in C."""
    text = f"""import W.A

@[extern {attribute}] opaque inC (n : UInt32) : UInt32

def c : Nat := (inC (UInt32.ofNat a)).toNat
"""
    (case / "w" / "W" / "C.lean").write_text(text)


def c_warning(case):
    extern(case, 'c inline "((1 / 0) + #1)"')


def c_error(case):
    extern(case, 'c inline "(#1 +)"')


def link_error(case):
    extern(case, '"w_no_such_symbol"')


def share(case, names, first):
    """Add the libraries `names`. `Main` has the root of an executable, and
    each other one has the modules under `W`. Lake builds them after the
    other targets, or before them."""
    path = case / "w" / "lakefile.toml"
    more = ", ".join(f'"{name}"' for name in names)
    old, new = ("defaultTargets = [", f"defaultTargets = [{more}, ") if first else ('"tool"]', f'"tool", {more}]')
    text = path.read_text()
    if old not in text:
        raise Failure(f"{path} has no {old}")
    text = text.replace(old, new, 1)
    for name in names:
        globs = "" if name == "Main" else 'globs = ["W.+"]\n'
        text += f'\n[[lean_lib]]\nname = "{name}"\n{globs}'
    path.write_text(text)


def shared(case):
    share(case, ["Parts", "Main"], first=False)


def shared_first(case):
    share(case, ["Parts", "Main", "More"], first=True)


# The name, a change before the first build, and a change after a Lake
# build. With a change after, the measured build starts from that state.
CASES = [
    ("clean", None, None),
    ("edit", None, edit_b),
    ("error", error_d, None),
    ("package not required", condition, None),
    ("warning", warn_d, None),
]

# The same for the project with the executables.
EXE_CASES = [
    ("clean", None, None),
    ("edit", None, edit_b),
    ("error", error_main, None),
    ("C warning", c_warning, None),
    ("C error", c_error, None),
    ("C error after a build", None, c_error),
    ("link error", link_error, None),
    ("shared modules", shared, None),
    ("shared modules, first", shared_first, None),
]


def fresh(src, project):
    if project.exists():
        shutil.rmtree(project)
    shutil.copytree(src, project)


def build_files(case, packages):
    """The hash of each file in `.lake/build` of each package."""
    files = {}
    for package in packages:
        root = case / package / ".lake" / "build"
        for path in sorted(root.rglob("*")):
            if path.is_file():
                key = f"{package}/{path.relative_to(root).as_posix()}"
                files[key] = hashlib.sha256(path.read_bytes()).hexdigest()
    return files


def build_bytes(case, packages):
    """The bytes of each file in `.lake/build` of each package."""
    files = {}
    for package in packages:
        root = case / package / ".lake" / "build"
        for path in sorted(root.rglob("*")):
            if path.is_file():
                files[f"{package}/{path.relative_to(root).as_posix()}"] = path.read_bytes()
    for path in [p for p in files if p.endswith(".exe")]:
        without_time(files, path)
    return files


def without_time(files, path):
    """The linker writes the time into an executable for Windows, and an id
    that it makes from all bytes, so two builds never give the same file.
    Take both out of the bytes to compare, and the hash of the file out of
    its `.hash` and `.trace`."""
    data = bytearray(files[path])

    def number(at, size=4):
        return int.from_bytes(data[at : at + size], "little")

    header = number(0x3C)
    if data[header : header + 4] != b"PE\0\0":
        raise Failure(f"{path} is not an executable for Windows")
    data[header + 8 : header + 12] = bytes(4)
    optional = header + 24
    if number(optional, 2) != 0x20B:
        raise Failure(f"{path} is not a 64-bit executable")
    # The table of the debug entries is the data directory 6.
    table, size = number(optional + 112 + 6 * 8), number(optional + 112 + 6 * 8 + 4)
    sections = optional + number(header + 20, 2)
    for section in range(sections, sections + 40 * number(header + 6, 2), 40):
        start, length = number(section + 12), number(section + 16)
        if size and start <= table < start + length:
            first = number(section + 20) + table - start
            for entry in range(first, first + size, 28):
                data[entry + 4 : entry + 8] = bytes(4)
                info = number(entry + 24)
                if data[info : info + 4] == b"RSDS":
                    data[info + 4 : info + 20] = bytes(16)
    files[path] = bytes(data)
    digest = files.get(f"{path}.hash")
    if digest:
        for name in (f"{path}.hash", f"{path}.trace"):
            if name in files:
                files[name] = files[name].replace(digest.strip(), b"HASH")


def side(zan, lake, src, case, variant, edit, use_zan):
    """Build one side of a case. The result has the exit codes and the
    files."""
    fresh(src, case)
    w = case / "w"
    if variant:
        variant(case)
    if edit:
        done = run([lake, "build"], cwd=w, env=lake_env(), check=False)
        if done.returncode != 0:
            raise Failure(f"the first lake build failed: {done.stdout}{done.stderr}")
        edit(case)
    if use_zan:
        done = run([zan, "build"], cwd=w, env=zan_env(), check=False)
        if FALLBACK in done.stdout + done.stderr:
            raise Failure(f"zan gave the build to Lake: {done.stderr.strip()}")
    else:
        done = run([lake, "build"], cwd=w, env=lake_env(), check=False)
    result = {
        "code": done.returncode,
        "log": done.stdout + done.stderr,
        "files": build_files(case, ["w", "dep"]),
        "bytes": build_bytes(case, ["w", "dep"]),
        "lean-path": lean_path(case / "w" / ".lake" / "build" / "lib" / "lean" / "W" / "A.trace"),
    }
    result["no-build"] = run([lake, "build", "--no-build"], cwd=w, env=lake_env(), check=False).returncode
    result["wfail"] = run([lake, "build", "--wfail"], cwd=w, env=lake_env(), check=False).returncode
    return result


def auto(zan, lake, src, case, row):
    """Build with `--engine auto`: zan builds what it can, and Lake does the
    rest with no note."""
    fresh(src, case)
    w = case / "w"

    def build(*args):
        done = run([zan, "build", "--engine", "auto", *args], cwd=w, env=zan_env(), check=False)
        log = done.stdout + done.stderr
        if done.returncode != 0:
            raise Failure(f"zan build {args} exited with {done.returncode}: {log}")
        if (FALLBACK in log) != ("--verbose" in args):
            raise Failure(f"zan build {args}: only --verbose has the note about Lake: {log}")
        return log

    log = build("--verify-with-lake")
    first, _ = counts(log)
    if not first or "Lake agrees" not in log:
        raise Failure(f"zan did not build from nothing: {log}")
    log = build()
    if "Up to date (" not in log or counts(log)[0] is not None:
        raise Failure(f"zan did not say that all is up to date: {log}")
    edit_b(case)
    log = build()
    built, up = counts(log)
    if not (built and up):
        raise Failure(f"zan did not build only the change: {log}")
    row["zan"] = f"{first} built, up to date, {built} built after a change, then Lake"

    lakefile = w / "lakefile.toml"
    lakefile.write_text(lakefile.read_text() + '\n[[lean_lib]]\nname = "Pre"\nprecompileModules = true\n')
    write(w / "Pre.lean", "def pre : Nat := 1\n")
    log = build("Pre")
    if counts(log)[0] is not None:
        raise Failure(f"Lake must build Pre: {log}")
    build("--verbose", "Pre")
    no_build = run([lake, "build", "--no-build", "Pre"], cwd=w, env=lake_env(), check=False).returncode
    row["codes"] = f"0/{no_build}/"
    row["files"] = len(build_files(case, ["w", "dep"]))
    if no_build != 0:
        raise Failure(f"lake build --no-build exited with {no_build}")


# The lakefile of a project with no manifest, and why zan gives the first
# build to Lake.
NO_MANIFEST = [
    ("lakefile.toml", 'name = "w"\ndefaultTargets = ["W"]\n\n[[lean_lib]]\nname = "W"\n', None),
    (
        "lakefile.toml",
        """name = "a-name.with a dot"
defaultTargets = ["W"]
packagesDir = "deps/lake"
fixedToolchain = true

[[lean_lib]]
name = "W"
""",
        None,
    ),
    (
        "lakefile.lean",
        "import Lake\nopen Lake DSL\n\npackage «my-w»\n\n@[default_target]\nlean_lib W\n",
        None,
    ),
    (
        "lakefile.lean",
        """import Lake
open Lake DSL

package w

post_update pkg do
  IO.FS.writeFile (pkg.dir / "hook.txt") "ran"

@[default_target]
lean_lib W
""",
        "post_update hooks",
    ),
]


def no_manifest(zan, lake, src, case, row):
    """The first build of a project with no `lake-manifest.json`. zan must
    write the file that Lake writes, also if a module has an error."""
    toolchain = (src / "w" / "lean-toolchain").read_text()

    def first(lakefile, text, module, use_zan):
        if case.exists():
            shutil.rmtree(case)
        w = case / "w"
        write(w / "lean-toolchain", toolchain)
        write(w / lakefile, text)
        write(w / "W.lean", module)
        tool, env = (zan, zan_env()) if use_zan else (lake, lake_env())
        done = run([tool, "build"], cwd=w, env=env, check=False)
        files = {
            path.name: path.read_bytes()
            for path in w.iterdir()
            if path.is_file()
        }
        return done, files | build_files(case, ["w"])

    good, bad = "def w : Nat := 1\n", 'def w : Nat := "one"\n'
    checks = [(*project, good) for project in NO_MANIFEST] + [(*NO_MANIFEST[0], bad)]
    for i, (lakefile, text, why, module) in enumerate(checks):
        ours, zan_files = first(lakefile, text, module, True)
        theirs, lake_files = first(lakefile, text, module, False)
        log = ours.stdout + ours.stderr
        if (theirs.returncode == 0) != (module == good):
            raise Failure(f"project {i}: lake build: {theirs.stdout}{theirs.stderr}")
        if ours.returncode != theirs.returncode:
            raise Failure(f"project {i}: exit code {ours.returncode}: {log}")
        if (FALLBACK in log) != (why is not None) or (why or "") not in log:
            raise Failure(f"project {i}: another builder than expected: {log}")
        if "lake-manifest.json" not in lake_files:
            raise Failure(f"project {i}: Lake wrote no manifest")
        differ = sorted(
            name
            for name in zan_files.keys() | lake_files.keys()
            if zan_files.get(name) != lake_files.get(name)
        )
        if differ:
            raise Failure(f"project {i}: these files differ: {differ}")
    row["zan"] = f"{len(checks)} projects, the same files"


def stale_plan(zan, lake, src, case, row):
    """Change an import while zan waits for the lock. zan must plan again
    and give the build to Lake."""
    fresh(src, case)
    w = case / "w"
    lakefile = w / "lakefile.toml"
    lakefile.write_text(lakefile.read_text() + '\n[[lean_lib]]\nname = "Pre"\nprecompileModules = true\n')
    write(w / "Pre.lean", "def pre : Nat := 1\n")
    lock = w / ".lake" / "zan" / "build.lock"
    lock.parent.mkdir(parents=True, exist_ok=True)
    log = case / "zan.log"
    with open(lock, "a") as held, open(log, "w") as err:
        fcntl.flock(held, fcntl.LOCK_EX)
        proc = subprocess.Popen(
            [str(zan), "build"], cwd=w, env=zan_env(), stdout=subprocess.DEVNULL, stderr=err
        )
        end = time.monotonic() + 300
        while "Waiting for" not in log.read_text():
            if proc.poll() is not None:
                raise Failure(f"zan exited with {proc.returncode} and did not wait: {log.read_text()}")
            if time.monotonic() > end:
                proc.kill()
                proc.wait()
                raise Failure(f"zan did not wait for the lock in 300 s: {log.read_text()}")
            time.sleep(0.05)
        (w / "W" / "D.lean").write_text("import W.A\nimport Pre\n\ndef d : Nat := a + pre + 5\n")
        fcntl.flock(held, fcntl.LOCK_UN)
    try:
        code = proc.wait(timeout=1800)
    except subprocess.TimeoutExpired:
        proc.kill()
        proc.wait()
        raise Failure("zan did not finish in 1800 s") from None
    text = log.read_text()
    wait = text.index("Waiting for")
    note = text.find(FALLBACK)
    if note < wait:
        raise Failure(f"zan did not give the build to Lake after the wait: {text}")
    line = text[note:].splitlines()[0]
    if not re.search(r"\bPre\b", line):
        raise Failure(f"the note does not name Pre: {line}")
    no_build = run([lake, "build", "--no-build"], cwd=w, env=lake_env(), check=False).returncode
    row["codes"] = f"{code}/{no_build}/"
    row["zan"] = f"waited, then Lake: {line.split(': ', 1)[-1]}"
    row["files"] = len(build_files(case, ["w", "dep"]))
    if code != 0 or no_build != 0:
        raise Failure(f"exit codes {code} and {no_build}: {text}")


def lean_path(trace):
    """The `LEAN_PATH` of the command line in the log of a `.trace` file."""
    if not trace.is_file():
        return None
    data = json.loads(trace.read_text())
    for entry in data.get("log", []):
        message = entry.get("message", "") if isinstance(entry, dict) else str(entry)
        for word in message.split():
            if word.startswith("LEAN_PATH="):
                return word.removeprefix("LEAN_PATH=")
    return None


def check_lean_path(case, lake_side, zan_side, row):
    """Lake puts the packages in `LEAN_PATH` in the reverse order of its
    workspace: the dependencies first, the root last."""
    want = os.pathsep.join(
        str(case / package / ".lake" / "build" / "lib" / "lean") for package in ["dep", "w"]
    )
    row["lean-path"] = lake_side["lean-path"] or ""
    if lake_side["lean-path"] != want:
        raise Failure(f"LEAN_PATH of Lake is {lake_side['lean-path']}, the script expects {want}")
    if zan_side["lean-path"] != want:
        raise Failure(f"LEAN_PATH of zan is {zan_side['lean-path']}, Lake gives {want}")


def compare_case(zan, lake, src, case, spec, where, row):
    name, variant, edit = spec
    unstable, diffs = where
    lake_side = side(zan, lake, src, case, variant, edit, use_zan=False)
    if name == "clean":
        again = side(zan, lake, src, case, variant, edit, use_zan=False)
        if set(again["files"]) != set(lake_side["files"]):
            raise Failure("two Lake builds have other files")
        unstable.update(p for p in again["files"] if again["files"][p] != lake_side["files"][p])
    zan_side = side(zan, lake, src, case, variant, edit, use_zan=True)
    if name == "clean":
        check_lean_path(case, lake_side, zan_side, row)
    row["files"] = len(lake_side["files"])
    row["codes"] = "/".join(str(lake_side[k]) for k in ("code", "no-build", "wfail"))
    for key in ("code", "no-build", "wfail"):
        if lake_side[key] != zan_side[key]:
            raise Failure(
                f"{key}: Lake {lake_side[key]}, zan {zan_side[key]}:\n{zan_side['log']}"
            )
    compare((lake_side["bytes"], zan_side["bytes"]), unstable, diffs, row)
    if "error" in name:
        if zan_side["code"] == 0:
            raise Failure("the build with an error exited with 0")
    elif zan_side["code"] != 0 or zan_side["no-build"] != 0:
        raise Failure(f"the build failed:\n{zan_side['log']}")
    if name == "warning" and zan_side["wfail"] == 0:
        raise Failure("lake build --wfail did not fail on the warning")
    built, up = counts(zan_side["log"])
    row["zan"] = f"{built} built, {up} up to date" if built is not None else ""
    if row["case"] == "exe: clean" and "linked 2 executables" not in zan_side["log"]:
        raise Failure(f"zan did not link the executables:\n{zan_side['log']}")
    if name == "C warning" and "division by zero" not in zan_side["log"]:
        raise Failure(f"zan did not show the warning of clang:\n{zan_side['log']}")
    if name == "edit" and not (built and up):
        raise Failure(f"zan must build some modules and find some up to date:\n{zan_side['log']}")
    if name == "clean":
        before = build_files(case, ["w", "dep"])
        verify = [zan, "build", "--engine", "native", "--verify-with-lake"]
        done = run(verify, cwd=case / "w", env=lake_env(), check=False)
        built, _ = counts(done.stdout + done.stderr)
        if "Lake agrees" not in done.stderr:
            raise Failure(f"zan did not ask Lake:\n{done.stdout}{done.stderr}")
        if done.returncode != 0 or built != 0 or FALLBACK in done.stderr:
            raise Failure(f"the second zan build did work:\n{done.stdout}{done.stderr}")
        if build_files(case, ["w", "dep"]) != before:
            raise Failure("the second zan build changed files")


def counts(log):
    """The numbers of the last line of a build of the engine."""
    marker = "zan built "
    for line in log.splitlines():
        if marker in line:
            words = line.split(marker, 1)[1].split()
            return int(words[0]), int(words[3])
    return None, None


def compare(pair, unstable, diffs, row):
    """Compare the files of Lake and zan byte for byte. Each file that
    differs goes in the row with its reason, and its diff goes in `diffs`.
    Only a file that also differs between two clean Lake builds may differ
    without a failure."""
    lake_files, zan_files = pair
    if set(lake_files) != set(zan_files):
        only_lake = sorted(set(lake_files) - set(zan_files))
        only_zan = sorted(set(zan_files) - set(lake_files))
        raise Failure(f"other files: only Lake {only_lake}, only zan {only_zan}")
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
        raise Failure(f"files differ: {bad}, see the diffs")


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


def slow_text(index, loops):
    lines = []
    if index >= SLOW_CHAINS:
        lines.append(f"import Slow.M{index - SLOW_CHAINS}")
    lines += [
        "",
        f"def work{index} (n : Nat) : Nat := Id.run do",
        f"  let mut s := {index}",
        "  for j in [0:n] do",
        "    s := (s * 31 + j) % 1000003",
        "  return s",
        "",
        f"#eval work{index} {loops}",
        "",
    ]
    return "\n".join(lines)


def write_slow(dir, toolchain, loops):
    if dir.exists():
        shutil.rmtree(dir)
    write(dir / "lean-toolchain", toolchain + "\n")
    write(dir / "lakefile.toml", 'name = "slow"\ndefaultTargets = ["Slow"]\n\n[[lean_lib]]\nname = "Slow"\n')
    for index in range(SLOW_MODULES):
        write(dir / "Slow" / f"M{index}.lean", slow_text(index, loops))
    last = range(SLOW_MODULES - SLOW_CHAINS, SLOW_MODULES)
    write(dir / "Slow.lean", "".join(f"import Slow.M{index}\n" for index in last))


def calibrate(lean, dir):
    """The loop count that makes the loop of one module take about two
    seconds. The start of `lean` is not part of it."""
    dir.mkdir(parents=True, exist_ok=True)
    file = dir / "Cal.lean"

    def took(loops):
        file.write_text(slow_text(0, loops))
        start = time.monotonic()
        run([lean, file])
        return time.monotonic() - start

    base = min(took(1) for _ in range(3))
    loops = 1_000_000
    while True:
        spent = took(loops) - base
        if spent > 1.0:
            break
        loops *= 4
    return int(loops * SECONDS_PER_MODULE / spent)


def oleans(project):
    return len(list((project / ".lake" / "build" / "lib" / "lean").rglob("*.olean")))


def lean_processes():
    """The pids of the running `lean` processes."""
    found = set()
    listing = run(["ps", "-A", "-o", "pid=,stat=,comm="]).stdout
    for line in listing.split("\n"):
        parts = line.split(None, 2)
        if len(parts) == 3 and not parts[1].startswith("Z"):
            if os.path.basename(parts[2].strip()) == "lean":
                found.add(int(parts[0]))
    return found


def wait_gone(pids, limit):
    end = time.monotonic() + limit
    while True:
        left = pids & lean_processes()
        if not left or time.monotonic() > end:
            return left
        time.sleep(0.05)


def kill_round(zan, lake, src, project, spec, expect, row):
    target, after = spec
    clean, clean_bytes, diffs = expect
    fresh(src, project)
    proc = subprocess.Popen(
        [str(zan), "build", "Slow"],
        cwd=project,
        env=zan_env(),
        stdout=subprocess.DEVNULL,
        stderr=subprocess.PIPE,
        start_new_session=True,
    )
    end = time.monotonic() + 600
    while oleans(project) < target:
        if proc.poll() is not None:
            raise Failure(f"zan exited with {proc.returncode} first: {proc.stderr.read().decode()}")
        if time.monotonic() > end:
            raise Failure(f"no {target} modules in 600 s")
        time.sleep(0.02)
    time.sleep(random.uniform(0, SECONDS_PER_MODULE))
    running = lean_processes()
    row["built"] = oleans(project)
    row["running"] = len(running)
    try:
        os.killpg(proc.pid, signal.SIGKILL)
    except (ProcessLookupError, PermissionError):
        # zan already ended. On macOS, killpg gives EPERM when the group
        # has only a zombie left.
        pass
    proc.wait()
    log = proc.stderr.read().decode()
    proc.stderr.close()
    if FALLBACK in log:
        raise Failure(f"zan gave the build to Lake: {log}")
    left = wait_gone(running, 5)
    if left:
        raise Failure(f"lean processes {sorted(left)} run after the kill")
    if after == "lake":
        done = run([lake, "build", "Slow"], cwd=project, env=lake_env(), check=False)
    else:
        done = run([zan, "build", "Slow"], cwd=project, env=zan_env(), check=False)
        if FALLBACK in done.stdout + done.stderr:
            raise Failure(f"zan gave the build to Lake: {done.stderr}")
    if done.returncode != 0:
        raise Failure(f"the build after the kill failed with {done.returncode}: {done.stdout}{done.stderr}")
    done = run([lake, "build", "--no-build", "Slow"], cwd=project, env=lake_env(), check=False)
    if done.returncode != 0:
        raise Failure(f"lake build --no-build found work: {done.stdout}{done.stderr}")
    files = build_files(project, ["."])
    row["files"] = len(files)
    if files != clean:
        compare((clean_bytes, build_bytes(project, ["."])), set(), diffs / f"kill-{target}-{after}", row)


def write_table(path, tag, rows, unstable, loops):
    lines = [
        f"## Engine of zan and Lake {tag} ({sys.platform})",
        "",
        f"{len(unstable)} files differ between two clean Lake builds"
        + (f": {', '.join(unstable)}." if unstable else "."),
        *([f"The modules of `slow` run a loop of {loops} steps."] if loops else []),
        "",
        "| Case | Files | Exit codes of Lake (build/--no-build/--wfail) | zan | Built at the kill"
        " | `lean` running | Files that differ | Result |",
        "|---|---|---|---|---|---|---|---|",
    ]
    for row in rows:
        lines.append(
            f"| {row['case']} | {row.get('files', '')} | {row.get('codes', '')} | {row.get('zan', '')}"
            f" | {row.get('built', '')} | {row.get('running', '')} | {row.get('differ', '') or 'none'}"
            f" | {row['result']} |"
        )
    paths = [row["lean-path"] for row in rows if row.get("lean-path")]
    if paths:
        lines += ["", f"`LEAN_PATH` of `W.A` from Lake and from zan: `{paths[0]}`"]
    path.write_text("\n".join(lines) + "\n")
    print(path.read_text())


if __name__ == "__main__":
    main()
