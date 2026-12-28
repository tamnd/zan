"""Build the real `repl` with `zan tool run`, and run it.

Usage: python -I run.py ZAN WORK

ZAN is a zan binary. WORK is an empty directory for the project and for the
store of zan. The script needs the network. It checks these runs:

- in a project, `repl` imports a module of the project
- a second run, offline, does not build again
- outside a project, `zanx` with `+TOOLCHAIN` runs the same program
- a version that is a commit
- each error with a hint. The script takes the command from the text of the
  hint and runs exactly this command.
- a toolchain by path, which is no release
- `zan gc`, and the command that its output names
- tools from other repositories: one with a `lakefile.toml`, one with a
  `lakefile.lean`, and one that uses Mathlib. zan asks before each build,
  here also on a terminal (not on Windows).

stdout must have only the JSON of `repl` in each run of a tool.
"""

import json
import os
import pathlib
import re
import shutil
import subprocess
import sys
import time

TOOLCHAIN = "v4.37.0"
# The repository of `repl` has no tag with this name.
NO_TAG = "v4.37.1"
URL = "https://github.com/leanprover-community/repl"
# EXPORT has no tag TOOLCHAIN, and DOCS has one. DOCS has a `lakefile.lean`,
# and MATH uses Mathlib.
EXPORT, DOCS = "leanprover/lean4export", "leanprover/doc-gen4"
MATH, MATH_TAG, MATH_EXE = "leanprover/cslib", "v4.37.1", "checkInitImports"
# The source of tag OLD does not compile with OTHER.
OLD, OTHER = "v4.35.0", "v4.36.0"
EXE = ".exe" if os.name == "nt" else ""


def main():
    # Lake writes characters that the code page of Windows does not have.
    sys.stdout.reconfigure(encoding="utf-8")
    zan, work = (pathlib.Path(arg).resolve() for arg in sys.argv[1:3])
    demo, empty = work / "demo", work / "empty"
    demo.mkdir(parents=True)
    empty.mkdir()
    zanx = work / f"zanx{EXE}"
    shutil.copy2(zan, zanx)
    env = dict(os.environ)
    env.update(
        ZAN_HOME=str(work / "home"),
        ZAN_CACHE_DIR=str(work / "cache"),
        ZAN_CONFIG_DIR=str(work / "config"),
        NO_COLOR="1",
    )

    def run(what, args, cwd, stdin="", ok=True, **more):
        start = time.monotonic()
        # Not `text=True`: Windows would change the ends of the lines.
        done = subprocess.run(
            [str(arg) for arg in args],
            cwd=cwd,
            env={**env, **more},
            input=stdin.encode(),
            capture_output=True,
            timeout=2400,
        )
        stdout, stderr = done.stdout.decode(), done.stderr.decode()
        print(f"== {what}: exit {done.returncode}, {time.monotonic() - start:.1f} s")
        print(stdout, stderr, sep="\n--- stderr\n", flush=True)
        if ok is not None and (done.returncode == 0) != ok:
            sys.exit(f"{what}: wrong exit code")
        return stdout, stderr

    def answer(what, stdout):
        """The text of the first message in the output, which is only JSON."""
        value, end = json.JSONDecoder().raw_decode(stdout.lstrip())
        if stdout.lstrip()[end:].strip():
            sys.exit(f"{what}: more text on stdout")
        return value["messages"][0]["data"]

    def check(what, got, want):
        if got != want:
            sys.exit(f"{what}: {got!r} and not {want!r}")

    (demo / "lakefile.toml").write_text(
        'name = "demo"\ndefaultTargets = ["Demo"]\n\n[[lean_lib]]\nname = "Demo"\n'
    )
    (demo / "Demo.lean").write_text("def answer := 42\n")
    (demo / "lean-toolchain").write_text(f"leanprover/lean4:{TOOLCHAIN}\n")
    run("build the project", [zan, "build"], demo)

    ask = json.dumps({"cmd": "import Demo\n#eval answer"}) + "\n\n"
    name = "first run"
    stdout, stderr = run(name, [zan, "tool", "run", "repl"], demo, ask)
    check(name, answer(name, stdout), "42")
    check(name, "Building repl" in stderr, True)

    name = "second run"
    stdout, stderr = run(
        name, [zan, "--offline", "tool", "run", "repl"], demo, ask
    )
    check(name, answer(name, stdout), "42")
    check(name, "Building repl" in stderr, False)

    name = "outside a project"
    ask = json.dumps({"cmd": "#eval 1 + 1"}) + "\n\n"
    stdout, stderr = run(name, [zanx, f"+{TOOLCHAIN}", "repl"], empty, ask)
    check(name, answer(name, stdout), "2")
    check(name, "Building repl" in stderr, False)

    # The commands in the texts of zan.
    def hint(what, text):
        """The one command that `text` names, as arguments."""
        found = re.findall(r"`(zanx? [^`]*)`", text)
        if len(found) != 1:
            sys.exit(f"{what}: not one command in the text: {found}")
        print(f"-- the text names: {found[0]}")
        first, *rest = found[0].split()
        return [{"zan": zan, "zanx": zanx}[first], *rest]

    def on_terminal(what, args, cwd, reply):
        """Run zan on a terminal and type `reply`. The result is the exit
        code and the text on the terminal."""
        import pty

        print(f"== {what}", flush=True)
        pid, terminal = pty.fork()
        if pid == 0:
            os.chdir(cwd)
            os.execve(args[0], [str(arg) for arg in args], env)
        text, sent = b"", False
        while True:
            try:
                part = os.read(terminal, 65536)
            except OSError:  # Linux, at the end of the program
                break
            if not part:
                break
            text += part
            if not sent and b"[y/N] " in text:
                os.write(terminal, reply + b"\n")
                sent = True
        code = os.waitstatus_to_exitcode(os.waitpid(pid, 0)[1])
        text = text.decode()
        print(text, f"exit {code}", sep="\n", flush=True)
        check(what, sent, True)
        return code, text

    def fails(what, args, cwd, code, **more):
        stdout, stderr = run(what, args, cwd, ok=False, **more)
        check(what, stdout, "")
        check(what, code in stderr, True)
        return stderr

    def evaluates(what, args, cwd, **more):
        stdout, stderr = run(what, args, cwd, ask, **more)
        check(what, answer(what, stdout), "2")
        return stderr

    # `repl@v4.36.0` in the help of `zan tool run`: a tag or a commit.
    evaluates("a tag", [zan, "tool", "run", f"repl@{TOOLCHAIN}"], demo)
    refs = subprocess.run(
        ["git", "ls-remote", URL, f"refs/tags/{TOOLCHAIN}", f"refs/tags/{TOOLCHAIN}^{{}}"],
        capture_output=True,
        check=True,
        text=True,
    ).stdout.split()
    # An annotated tag has a second line with its commit.
    evaluates("a commit", [zanx, f"repl@{refs[-2]}"], demo)
    evaluates(
        "a sandbox, for a built tool",
        [zanx, f"+{TOOLCHAIN}", "repl"],
        empty,
        LAKE_SANDBOX="1",
    )

    name = "unknown tool"
    stderr = fails(name, [zanx, "other"], demo, "Z0209")
    evaluates(f"{name}, hint", hint(name, stderr), demo)

    name = "bad version"
    stderr = fails(name, [zanx, "repl@"], demo, "Z0404")
    evaluates(f"{name}, hint", hint(name, stderr), demo)

    name = "no tag"
    (demo / "lean-toolchain").write_text(f"leanprover/lean4:{NO_TAG}\n")
    stderr = fails(name, [zanx, f"repl@{NO_TAG}"], demo, "Z0404")
    command = hint(name, stderr)
    check(name, command[1:], [f"repl@{TOOLCHAIN}"])
    stderr = fails(f"{name}, offline", command, demo, "Z0101", ZAN_OFFLINE="1")
    check(name, "without --offline" in stderr, True)
    stderr = fails(f"{name}, sandbox", command, demo, "Z0318", LAKE_SANDBOX="1")
    check(name, "without `LAKE_SANDBOX`" in stderr, True)
    # These two hints say to run the same command again. With no version in
    # the command, zan takes the one of the hint.
    stderr = evaluates(f"{name}, no version", [zanx, "repl"], demo)
    check(name, f"so zan uses its version `{TOOLCHAIN}`" in stderr, True)
    check(name, f"the source of repl {TOOLCHAIN} is for" in stderr, True)
    stderr = evaluates(f"{name}, hint", command, demo)
    check(name, "Building repl" in stderr, False)

    name = "a version that does not compile"
    stderr = fails(name, [zanx, f"+{OTHER}", f"repl@{OLD}"], empty, "Z0202")
    command = hint(name, stderr)
    check(name, command[1:], [f"+{OLD}", "repl"])
    evaluates(f"{name}, hint", command, empty)

    name = "local toolchain"
    lean = run(
        "directory of a toolchain",
        [zan, f"+{TOOLCHAIN}", "toolchain", "which", "lean"],
        empty,
    )[0].strip()
    # A path in `lean-toolchain` is a toolchain that is no release.
    (empty / "lean-toolchain").write_text(f"{pathlib.Path(lean).parent.parent}\n")
    stderr = fails(name, [zanx, "repl"], empty, "Z0501")
    evaluates(f"{name}, hint", hint(name, stderr), empty)

    # Tools of other repositories, with the toolchain TOOLCHAIN.
    name = "a repository with no such tag"
    (demo / "lean-toolchain").write_text(f"leanprover/lean4:{TOOLCHAIN}\n")
    stderr = fails(name, [zanx, EXPORT], demo, "Z0404")
    command = hint(name, stderr)
    name = "a repository with no yes"
    stderr = fails(name, command, demo, "Z0321")
    check(name, f"source: https://github.com/{EXPORT}" in stderr, True)
    command = hint(name, stderr)
    check(name, command[1], "--yes")
    # `zanx` gives the tool each argument after its name, also `--`.
    export = ["Init.Prelude", "--", "Nat"]
    stdout, stderr = run(f"{name}, hint", [*command, *export], demo)
    check(name, '"Nat"' in stdout, True)
    name = "a repository that is built"
    again = [arg for arg in command if arg != "--yes"]
    stdout, stderr = run(name, [*again, *export], demo, ZAN_OFFLINE="1")
    check(name, '"Nat"' in stdout, True)
    check(name, "Building" in stderr, False)

    fails(
        "a repository that is not there",
        [zanx, f"{EXPORT}-no-such-repository"],
        demo,
        "Z0",
    )

    name = "a lakefile in Lean"
    stderr = fails(name, [zanx, DOCS], demo, "Z0321")
    check(name, "only the lakefile tells it" in stderr, True)
    if os.name == "nt":
        stdout, _ = run(name, [zanx, "--yes", "--exe", "doc-gen4", DOCS, "--help"], demo)
        check(name, "USAGE" in stdout, True)
    else:
        code, text = on_terminal(f"{name}, no", [zanx, DOCS, "--help"], demo, b"n")
        check(name, (code, "zan built nothing" in text), (1, True))
        code, text = on_terminal(f"{name}, yes", [zanx, DOCS, "--help"], demo, b"y")
        check(name, (code, "USAGE" in text), (0, True))

    if sys.platform == "linux":
        name = "a tool with Mathlib"
        tool = [f"+{MATH_TAG}", "--exe", MATH_EXE, MATH]
        stderr = fails(name, [zanx, *tool], empty, "Z0321")
        check(name, "Mathlib: " in stderr, True)
        before = shutil.disk_usage(work).free
        # The program looks at the directory where it runs, which has no
        # files of its repository, so its exit code says nothing.
        command = hint(name, stderr)
        stderr = run(f"{name}, yes", command, empty, ok=None)[1]
        check(name, "uses Mathlib" in stderr, True)
        check(name, len(list((work / "cache/tools-v1/run").glob("*/*cslib*.ok"))), 1)
        print(f"-- disk: {(before - shutil.disk_usage(work).free) >> 20} MB")

    left = [p.name for p in (work / "cache/tmp").glob("work.*")]
    check("work directories", left, [])

    name = "gc"
    stdout, stderr = run(name, [zan, "gc"], demo)
    lines = [line for line in (stdout + stderr).splitlines() if "built tool" in line]
    kept = [line for line in lines if line.startswith("Kept")]
    check(name, len(kept), 1)
    command = re.findall(r"`(zan gc [^`]*)`", kept[0])
    check(name, command, ["zan gc --keep-days 0"])
    run(f"{name}, hint", [zan, *command[0].split()[1:]], demo)
    check(name, list((work / "cache/tools-v1/run").glob("*/*.ok")), [])


main()
