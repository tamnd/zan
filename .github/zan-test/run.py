"""Check that `zan test` is `lake test`, and that several drivers work. Check
the same for `zan lint` and `zan check`.

Usage: python -I run.py ZAN WORK OUT

ZAN is a zan binary. WORK is an empty directory for the projects, and OUT gets
the table of the results.

Part 1 has no `zan.toml`. For each toolchain and each kind of driver, the
script makes a new project and runs `lake test` two times, with the `lake` of
the toolchain. Then it makes the same project at the same path and runs
`zan test` two times. The first run builds, and the second one finds the build.
The exit code, stdout and stderr must be the same. Only the build times are
left out, such as `(1.2s)`. A driver that must run must also show it, so two
runs that fail in the same way do not pass.

A project with a dependency gets its manifest from `lake update`, and so does
one for `lake check`. One case has no manifest: the first `zan test` must show
one warning more than `lake test`, that it cannot plan the build. All else must
be the same, also the second run.

Part 2 has drivers in `zan.toml`. All must run in order, each one time, and
the exit code must be that of the first one that failed. A name that is not a
driver must stop the command before a driver runs, and so must a dependency
with no manifest.

Part 3 is part 1 for `lake lint` and `lake check`. Here `zan plan` runs first,
because `zan check` uses only what zan saved before. On Linux, the linters of
Lake and `lake check` must succeed. In other cases Lake can fail, and the table
then gives the last line that it wrote. `check` runs only one time.

Part 4 runs programs with `lake exe` and `zan run`. The exit code and stdout
must be the same: the program prints its arguments, its directory, its stdin
and the environment that Lake gives it. When nothing is left to build, stderr
must be the same too.

The exit status is 0 only if all is right.
"""

import os
import pathlib
import re
import shutil
import stat
import subprocess
import sys

TOOLCHAINS = ["v4.31.0", "v4.36.0", "v4.38.0-rc2"]
TIME = re.compile(rb" \(\d+(\.\d+)?(ms|s|m|h)\)")
PID = re.compile(rb"(?<=^dyld)\[\d+\]", re.MULTILINE)

DEP = {
    "dep/lakefile.lean": """import Lake
open Lake DSL

package dep

lean_exe probe where
  root := `Probe

script «dep-script» (args) do
  IO.println s!"ran dep-script {args}"
  return 0
""",
    "dep/Probe.lean": 'def main (args : List String) : IO UInt32 := do\n'
    '  IO.println s!"ran probe {args}"\n  return 0\n',
}

HEAD = "import Lake\nopen Lake DSL\n\n"
SMOKE = """def main (args : List String) : IO UInt32 := do
  IO.println s!"ran smoke {args}"
  IO.eprintln "smoke wrote to stderr"
  return if args.contains "fail" then 7 else 0
"""
LIB = '[[lean_lib]]\nname = "Tests"\n'
EXE = '[[lean_exe]]\nname = "smoke-two"\nroot = "Smoke"\n'
REQUIRE = '\n[[require]]\nname = "dep"\npath = "dep"\n'
GOOD = {"Tests.lean": '#eval IO.println "ran Tests"\n'}
BAD = {"Tests.lean": "example : 1 = 2 := rfl\n"}


def toml(driver, rest, key="testDriver"):
    line = f'{key} = "{driver}"\n' if driver else ""
    return {"lakefile.toml": f'name = "demo"\n{line}\n{rest}'}


def script(attribute):
    return {
        "lakefile.lean": f"""{HEAD}package demo

@[{attribute}]
script «run-all» (args) do
  IO.println s!"ran run-all {{args}}"
  IO.eprintln "run-all wrote to stderr"
  return if args.contains "fail" then 4 else 0
"""
    }


def lean_exe(attribute):
    return {
        "lakefile.lean": f"{HEAD}package demo\n\n@[{attribute}]\n"
        "lean_exe «smoke-two» where\n  root := `Smoke\n",
        "Smoke.lean": SMOKE,
    }


# The name, the files, the arguments, the exit code of `lake test`, and a text
# of stdout if the driver must run.
CASES = [
    ("script", script("test_driver"), ["a", "b c"], 0, "ran run-all [a, b c]"),
    ("script that fails", script("test_driver"), ["fail"], 4, "ran run-all [fail]"),
    ("exe", lean_exe("test_driver"), ["a", "--", "-v"], 0, "ran smoke [a, --, -v]"),
    ("exe in TOML", toml("«smoke-two»", EXE) | {"Smoke.lean": SMOKE}, [], 0, "ran smoke []"),
    ("exe that fails", toml("«smoke-two»", EXE) | {"Smoke.lean": SMOKE}, ["fail"], 7, "ran smoke"),
    # Lake finds this driver only with the escapes.
    ("exe with no escapes", toml("smoke-two", EXE) | {"Smoke.lean": SMOKE}, [], 1, None),
    ("library", toml("Tests", LIB) | GOOD, [], 0, None),
    ("library that fails", toml("Tests", LIB) | BAD, [], 1, None),
    ("library with arguments", toml("Tests", LIB) | GOOD, ["a"], 1, None),
    ("exe of a dependency", toml("dep/probe", REQUIRE) | DEP, ["a"], 0, "ran probe [a]"),
    ("script of a dependency", toml("dep/«dep-script»", REQUIRE) | DEP, [], 0, "ran dep-script []"),
    ("no driver", toml("", LIB) | GOOD, [], 1, None),
    ("unknown driver", toml("Typo", LIB) | GOOD, [], 1, None),
]

LINTED = toml("", 'defaultTargets = ["Demo"]\n\n[[lean_lib]]\nname = "Demo"\n') | {
    "Demo.lean": "import Demo.Basic\n",
    "Demo/Basic.lean": "/-- One is one. -/\ntheorem one_is_one : 1 = 1 := rfl\n",
}
# As CASES, with the whole command line. With no exit code, that of Lake can be
# each one, but see `must_succeed`.
LINT_CASES = [
    ("lint script", script("lint_driver"), ["lint", "--", "a", "b c"], 0, "ran run-all [a, b c]"),
    ("lint script that fails", script("lint_driver"), ["lint", "--", "fail"], 4, "ran run-all"),
    ("lint exe", lean_exe("lint_driver"), ["lint", "--", "--", "-v"], 0, "ran smoke [--, -v]"),
    (
        "lint exe of a dependency",
        toml("dep/probe", REQUIRE, "lintDriver") | DEP,
        ["lint"],
        0,
        "ran probe []",
    ),
    ("lint library", toml("Tests", LIB, "lintDriver") | GOOD, ["lint"], 1, None),
    ("no lint driver", LINTED, ["lint"], 1, None),
    ("builtin lint", LINTED, ["lint", "--builtin-lint"], None, None),
    ("builtin lint of a module", LINTED, ["lint", "--builtin-only", "Demo.Basic"], None, None),
    ("check", LINTED, ["check"], None, None),
    ("check with JSON", LINTED, ["check", "--json"], None, None),
    ("check with no sandbox", LINTED, ["check", "--inadvisably-no-sandbox"], None, None),
    ("check with a name", LINTED, ["check", "Demo"], 1, None),
]

PROGRAM = """def main (args : List String) : IO UInt32 := do
  IO.println s!"ran {args} in {← IO.currentDir}"
  for name in ["LAKE", "LAKE_HOME", "LEAN", "LEAN_PATH", "LEAN_SRC_PATH", "LEAN_SYSROOT"] do
    IO.println s!"{name}: {(← IO.getEnv name).getD "none"}"
  IO.println s!"stdin: {← (← IO.getStdin).getLine}"
  IO.eprintln "wrote to stderr"
  return if args.contains "fail" then 7 else 0
"""
PROGRAMS = toml("", EXE + REQUIRE) | DEP | {"Smoke.lean": PROGRAM, "sub/file": ""}
CANNOT_PLAN = b"warning: zan cannot plan the build, so it does not check it: "
NO_MANIFEST = b"there is no lake-manifest.json"
SEVERAL = {
    "lakefile.lean": f"""{HEAD}package demo

require dep from "dep"

lean_lib Tests

lean_exe «smoke-two» where
  root := `Smoke

@[test_driver]
script «run-all» (args) do
  IO.println s!"ran run-all {{args}}"
  return if args.contains "fail" then 4 else 0

script other (args) do
  IO.println s!"ran other {{args}}"
  return 0
""",
    "Smoke.lean": SMOKE,
    "zan.toml": '[test]\ndrivers = ["smoke-two", "demo/run-all", "Tests", "other", '
    '"dep/probe", "demo/smoke-two", "dep/dep-script"]\n',
} | GOOD | DEP


def main():
    # Lake writes a `✔`, and the code page of Windows has none.
    sys.stdout.reconfigure(encoding="utf-8")
    sys.stderr.reconfigure(encoding="utf-8")
    zan, work, out = (pathlib.Path(arg).resolve() for arg in sys.argv[1:4])
    out.mkdir(parents=True, exist_ok=True)
    rows = []
    try:
        for version in TOOLCHAINS:
            toolchain = f"leanprover/lean4:{version}"
            done = run([zan, "toolchain", "install", toolchain], work.parent)
            if done.returncode != 0:
                sys.exit(f"cannot install {toolchain}:\n{text(done.stderr)}")
            for case in CASES:
                rows.append((version, case[0], *same_as_lake(zan, work, version, case)))
                show(rows[-1])
            for case in LINT_CASES:
                rows.append((version, case[0], *same_as_lake(zan, work, version, case, whole=True)))
                show(rows[-1])
            for function in (no_manifest, needs_manifest, wrong_name, several, programs):
                name = function.__doc__
                rows.append((version, name, function(zan, work, version), ""))
                show(rows[-1])
    finally:
        write_table(out / "table.md", rows)
    if any(faults for _, _, faults, _ in rows):
        sys.exit("zan test is not right, see above")


def show(row):
    version, name, faults, codes = row
    note = f" (Lake: {codes})" if codes else ""
    print(f"{version} {name}: {'ok' if not faults else 'FAULT'}{note}", flush=True)
    for fault in faults:
        print("  " + fault.replace("\n", "\n  "), flush=True)


def must_succeed(words, version):
    """Tell if this command of part 3 must succeed. `lake check` is in Lake
    from v4.36.0 on."""
    if sys.platform != "linux":
        return False
    if words[0] == "lint":
        return any(word.startswith("--builtin-") for word in words)
    return version != "v4.31.0"


def same_as_lake(zan, work, version, case, whole=False, manifest=True):
    """Give the faults of one case of part 1, or of part 3 if the case has the
    whole command line. Also give the exit codes of Lake."""
    _, files, args, code, shows = case
    words = args if whole else ["test", *(["--", *args] if args else [])]
    if whole and code is None and must_succeed(words, version):
        code = 0
    project = fresh(zan, work, version, files, manifest)
    lake = lake_of(zan, project)
    # `lake check` checks all of `Init` each time: about one minute.
    runs = range(1 if words[0] == "check" else 2)
    first = [run([lake, *words], project) for _ in runs]
    project = fresh(zan, work, version, files, manifest)
    if whole:
        run([zan, "plan"], project)
    second = [run([zan, *words], project) for _ in runs]
    faults = []
    if not manifest:
        warning, _, second[0].stderr = second[0].stderr.partition(b"\n")
        if not warning.startswith(CANNOT_PLAN) or NO_MANIFEST not in warning:
            faults.append(f"run 1: the first line is not the warning of zan: {text(warning)}")
    if "smoke-two" in "".join(files.values()):
        # Lake writes the name with escapes, and zan must find it. On Windows,
        # Lean cannot read a `«` in an argument.
        for name in ("smoke-two",) if os.name == "nt" else ("smoke-two", "«smoke-two»"):
            build = run([zan, "build", name], project)
            if build.returncode != 0 or b"cannot plan" in build.stderr:
                faults.append(f"zan build {name}:\n{text(build.stderr)}")
    for number, (a, b) in enumerate(zip(first, second), 1):
        if code is not None and a.returncode != code:
            faults.append(f"run {number}: lake {words[0]} exited with {a.returncode}, not {code}")
        if shows and shows not in text(a.stdout):
            faults.append(f"run {number}: the driver of lake {words[0]} did not run")
        if a.returncode != b.returncode:
            faults.append(f"run {number}: exit code {a.returncode} of Lake, {b.returncode} of zan")
        for name in ("stdout", "stderr"):
            of_lake, of_zan = (
                PID.sub(b"", TIME.sub(b"", getattr(done, name))) for done in (a, b)
            )
            if of_lake != of_zan:
                faults.append(
                    f"run {number}: other {name}\n--- lake\n{text(of_lake)}\n--- zan\n{text(of_zan)}"
                )
        if faults and number == 1:
            faults.append(f"stderr of lake {words[0]}:\n{text(a.stderr)}")
    codes = ", ".join(str(done.returncode) for done in first)
    if code is None and first[-1].returncode != 0:
        lines = text(first[-1].stderr or first[-1].stdout).split("\n")
        codes += ": " + next((line.strip() for line in reversed(lines) if line.strip()), "")
    return faults, codes


def no_manifest(zan, work, version):
    """a dependency and no manifest"""
    files = toml("dep/«dep-script»", REQUIRE) | DEP
    case = ("", files, ["a"], 0, "ran dep-script [a]")
    faults, _ = same_as_lake(zan, work, version, case, manifest=False)
    return faults


def needs_manifest(zan, work, version):
    """drivers in zan.toml, a dependency and no manifest"""
    project = fresh(zan, work, version, SEVERAL, manifest=False)
    done = run([zan, "test"], project)
    faults = []
    expect(faults, done, 1, [])
    message = text(done.stderr)
    if not message.startswith("error[Z0320]: ") or "hint: Run `zan sync` " not in message:
        faults.append(f"no Z0320 with its hint:\n{message}")
    if (project / "lake-manifest.json").exists() or (project / ".lake/build").exists():
        faults.append("Lake ran before the error")
    return faults


def several(zan, work, version):
    """several drivers"""
    project = fresh(zan, work, version, SEVERAL)
    faults = []
    # `Tests` is a library: its text is in the build log, on stderr or stdout.
    every = ["run-all []", "smoke []", "other []", "probe []", "dep-script []"]
    expect(faults, run([zan, "test"], project), 0, every)
    names = ["other", "smoke-two", "run-all", "dep/probe", "demo/other"]
    done = run([zan, "test", *names, "--", "fail"], project)
    expect(faults, done, 7, ["other [fail]", "smoke [fail]", "run-all [fail]", "probe [fail]"])
    expect(faults, run([zan, "test", "Tests"], project), 0, [])
    expect(faults, run([zan, "test", "Tests", "other", "--", "a"], project), 2, [])
    # Lake and other tools do not see the settings of zan.
    expect(faults, run([lake_of(zan, project), "test"], project), 0, ["run-all []"])
    return faults


def wrong_name(zan, work, version):
    """a name that is not a driver"""
    faults = []
    for name in ("othre", "dep/Smoke", "nothing/probe", "Demo"):
        files = SEVERAL | {"zan.toml": f'[test]\ndrivers = ["smoke-two", "{name}"]\n'}
        done = run([zan, "test"], fresh(zan, work, version, files))
        expect(faults, done, 1, [])
        if f"names the test driver `{name}`, but" not in text(done.stderr):
            faults.append(f"no message for `{name}`:\n{text(done.stderr)}")
    return faults


def programs(zan, work, version):
    """programs of zan run"""
    # The words after `lake exe`, then those after `zan run`.
    lines = [
        (["smoke-two", "a", "b c"], ["smoke-two", "a", "b c"]),
        (["smoke-two", "a", "b c"], ["smoke-two", "a", "b c"]),
        (["smoke-two", "fail"], ["--", "fail"]),
        (["smoke-two", "--json", "--", "-v"], ["smoke-two", "--json", "--", "-v"]),
        (["smoke-two", "--", "-v"], ["demo/smoke-two", "--", "--", "-v"]),
        (["dep/probe", "a"], ["dep/probe", "a"]),
        (["dep/probe", "a"], ["probe", "a"]),
    ]
    project = fresh(zan, work, version, PROGRAMS)
    lake = lake_of(zan, project)
    first = [run([lake, "exe", *words], project, b"hello\n") for words, _ in lines]
    project = fresh(zan, work, version, PROGRAMS)
    second = [run([zan, "run", *words], project, b"hello\n") for _, words in lines]
    faults = []
    built = set()
    for (words, _), a, b in zip(lines, first, second):
        same = (a.returncode, a.stdout) == (b.returncode, b.stdout)
        # Lake says what it builds, and `lake build` also says that it is done.
        if words[0] in built:
            lines = b.stderr.splitlines(keepends=True)
            rest = [line for line in lines if not line.startswith(b"Build completed ")]
            same = same and a.stderr == b"".join(rest)
        built.add(words[0])
        if not same or not text(a.stdout).startswith("ran "):
            faults.append(
                f"{b.args[1:]}: exit code {b.returncode}, not {a.returncode}\n"
                f"--- lake\n{text(a.stdout)}\n{text(a.stderr)}\n"
                f"--- zan\n{text(b.stdout)}\n{text(b.stderr)}"
            )
    # The program runs where the user is, also with the project one level up.
    done = run([zan, "run", "smoke-two"], project / "sub", b"")
    if done.returncode != 0 or f"ran [] in {project / 'sub'}" not in text(done.stdout):
        faults.append(f"in a subdirectory: {text(done.stdout)}\n{text(done.stderr)}")
    done = run([zan, "run", "smoke-to"], project)
    if done.returncode != 1 or "Did you mean `smoke-two`?" not in text(done.stderr):
        faults.append(f"a wrong name: {text(done.stderr)}")
    (project / "Smoke.lean").write_text("example : 1 = 2 := rfl\n", encoding="utf-8")
    done = run([zan, "run", "smoke-two"], project)
    if done.returncode != 1 or done.stdout:
        faults.append(f"a program with an error: {done.returncode}\n{text(done.stdout)}")
    return faults


def expect(faults, done, code, ran):
    """Check the exit code, and the drivers that ran, in order."""
    if b"cannot plan" in done.stderr:
        faults.append(f"{done.args[1:]}: zan has no plan\n{text(done.stderr)}")
    lines = [line.strip() for line in text(done.stdout).splitlines()]
    found = [line[4:] for line in lines if line.startswith("ran ") and line != "ran Tests"]
    if done.returncode != code or found != ran:
        faults.append(
            f"{done.args[1:]}: exit code {done.returncode}, not {code}, ran {found}, not {ran}\n"
            f"{text(done.stdout)}\n{text(done.stderr)}"
        )


def run(args, cwd, stdin=None):
    return subprocess.run([str(arg) for arg in args], cwd=cwd, capture_output=True, input=stdin)


def text(data):
    return data.decode("utf-8", "replace")


def fresh(zan, work, version, files, manifest=True):
    """Make the project new, always at the same path."""
    project = work / "demo"
    if project.exists():
        shutil.rmtree(project, onerror=writable)
    for name, content in files.items():
        path = project / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(content.encode())
    (project / "lean-toolchain").write_bytes(f"leanprover/lean4:{version}\n".encode())
    # `lake check` stops if there is no manifest.
    if manifest and (DEP.keys() <= files.keys() or files is LINTED):
        done = run([lake_of(zan, project), "update"], project)
        if done.returncode != 0:
            sys.exit(f"no manifest for {version}:\n{text(done.stderr)}")
    return project


def lake_of(zan, project):
    lake = pathlib.Path(text(run([zan, "toolchain", "which", "lake"], project).stdout).strip())
    if not lake.is_file():
        sys.exit(f"no lake for {project}: {lake}")
    return lake


def writable(function, path, _):
    """Windows does not delete a file that is read-only."""
    os.chmod(path, stat.S_IWRITE)
    function(path)


def write_table(path, rows):
    lines = ["| Lean | Case | Result | Exit codes of Lake |", "| --- | --- | --- | --- |"]
    for version, name, faults, codes in rows:
        result = "ok" if not faults else "FAULT"
        lines.append(f"| {version} | {name} | {result} | {codes.replace('|', '/')} |")
    path.write_text("\n".join(lines) + "\n", encoding="utf-8")


if __name__ == "__main__":
    main()
