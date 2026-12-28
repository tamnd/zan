"""Stop the build engine of zan at random moments, and check that the next
build is right.

Usage: python -I kill.py ZAN TAG WORK OUT [--rounds N] [--aimed N] [--seed N]
                 [--no-exe]

The project has one base module, chains of modules on top of it, and an
executable. State A and state B of its sources give a different value to
each module, so each file that Lean writes is different too.

Each round starts from a clean Lake build of state A, changes all sources to
state B, and starts `zan build` with the engine. Then it sends SIGKILL to zan
and all its processes. A random round does this at a random time of the
build. An aimed round waits until a new file of a random module is there, and
kills in the next moment, when the new files and the old trace could be there
together.

Half of the rounds then undo the change. The other half keep it. After that,
`lake build` or zan builds again. The build must pass, `lake build
--no-build` must find nothing to build, and each file must be the same, byte
for byte, as in a clean Lake build of that state.

`--no-exe` leaves out the executable. OUT gets `kill.json` and `kill.md`.
"""

import argparse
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

CHAINS = 4
MODULES = 16
LIB = pathlib.Path(".lake/build/lib/lean")
IR = pathlib.Path(".lake/build/ir")
# `lean`, `clang`, the linker and zan write a file under another name first:
# `M.c.tmp12`, `M.olean.tmp.12`, `killed.tmpb961a4b`,
# `M.c.o-1a2b3c4d.export.tmp`, `.M.trace.12-3.tmp`. A killed one leaves that
# file, and nothing reads it.
LEFT = re.compile(
    r"\.tmp\.?[0-9]+$|\.tmp[0-9a-f]{7}$|-[0-9a-f]{8}\.[a-z.]+\.tmp$|^\..*\.[0-9]+-[0-9]+\.tmp$"
)


class Failure(Exception):
    """A round did not pass."""


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("zan", type=pathlib.Path)
    parser.add_argument("tag")
    parser.add_argument("work", type=pathlib.Path)
    parser.add_argument("out", type=pathlib.Path)
    parser.add_argument("--rounds", type=int, default=50)
    parser.add_argument("--aimed", type=int, default=20)
    parser.add_argument("--seed", type=int, default=1)
    parser.add_argument("--no-exe", action="store_true")
    args = parser.parse_args()
    zan, work, out = args.zan.resolve(), args.work.resolve(), args.out.resolve()
    work.mkdir(parents=True, exist_ok=True)
    out.mkdir(parents=True, exist_ok=True)

    toolchain = f"leanprover/lean4:{args.tag}"
    run([zan, "toolchain", "install", toolchain])
    project = work / "project"
    write_project(project, toolchain, not args.no_exe)
    lake = pathlib.Path(run([zan, "toolchain", "which", "lake"], cwd=project).stdout.strip())
    run([lake, "update"], cwd=project)

    clean, unstable = {}, set()
    for state in "AB":
        runs = []
        for _ in range(2):
            shutil.rmtree(project / ".lake", ignore_errors=True)
            write_state(project, state)
            run([lake, "build"], cwd=project)
            runs.append(tree(project))
        clean[state] = runs[1]
        unstable |= {name for name in runs[0] if runs[0][name] != runs[1].get(name)}
        shutil.copytree(project / ".lake", work / state)
    same = [name for name in clean["A"] if clean["A"][name] == clean["B"].get(name)]
    if any(name.endswith((".olean", ".trace")) for name in same):
        sys.exit(f"these files do not depend on the state: {same}")

    # The time of one full build of zan, for the random moments.
    start_from(project, work / "A", "B")
    start = time.monotonic()
    done = run([zan, "build"], cwd=project)
    length = time.monotonic() - start
    if "Lake does the build" in done.stdout + done.stderr:
        sys.exit(f"zan gave the build to Lake: {done.stderr}")
    print(f"a full build takes {length:.1f} s, unstable: {sorted(unstable)}", flush=True)

    rng = random.Random(args.seed)
    rows = []
    for number in range(args.rounds + args.aimed):
        row = {
            "round": number + 1,
            "undo": number % 2 == 0,
            "next": "zan" if rng.random() < 0.3 else "lake",
        }
        if number < args.rounds:
            row["after"] = round(rng.uniform(0, length), 3)
        else:
            row["aim"] = rng.choice(targets(not args.no_exe))
            row["after"] = round(rng.uniform(0, 0.04), 3)
        start_from(project, work / "A", "B")
        try:
            kill_round(zan, lake, project, clean, unstable, row)
            row["result"] = "pass"
        except Failure as e:
            row["result"] = f"FAIL: {e}"
        print(json.dumps(row), flush=True)
        rows.append(row)
    report(args.tag, rows, out)


def report(tag, rows, out):
    bad = [row for row in rows if row["result"] != "pass"]
    inside = [row for row in rows if row.get("killed")]
    lines = [
        f"## Builds of zan stopped with SIGKILL, Lean {tag} ({sys.platform})",
        "",
        f"{len(rows)} rounds, {len(inside)} of them stopped a running build, {len(bad)} failed.",
        "",
    ]
    lines += [f"- round {row['round']}: {row['result']}" for row in bad]
    (out / "kill.json").write_text(json.dumps(rows, indent=1) + "\n")
    (out / "kill.md").write_text("\n".join(lines) + "\n")
    print("\n".join(lines))
    if bad:
        sys.exit(1)
    if len(inside) * 10 < len(rows) * 7:
        sys.exit("too few rounds stopped a running build")


def kill_round(zan, lake, project, clean, unstable, row):
    aim = project / row["aim"] if "aim" in row else None
    old = aim.stat().st_mtime_ns if aim else None
    proc = subprocess.Popen(
        [str(zan), "build"],
        cwd=project,
        env=environment(),
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
        start_new_session=True,
    )
    while aim and proc.poll() is None and stamp(aim) in (None, old):
        time.sleep(0.002)
    time.sleep(row["after"])
    row["killed"] = proc.poll() is None
    try:
        os.killpg(proc.pid, signal.SIGKILL)
    except (ProcessLookupError, PermissionError):
        # zan already ended. On macOS, killpg gives EPERM when the group
        # has only a zombie left.
        pass
    proc.wait()
    # A `lean` that got the signal can take a moment to go away.
    time.sleep(0.2)

    state = "A" if row["undo"] else "B"
    write_state(project, state)
    command = [lake, "build"] if row["next"] == "lake" else [zan, "build"]
    done = run(command, cwd=project, check=False)
    if done.returncode != 0:
        raise Failure(f"the next build failed: {done.stdout[-2000:]}{done.stderr[-2000:]}")
    done = run([lake, "build", "--no-build"], cwd=project, check=False)
    if done.returncode != 0:
        raise Failure(f"lake build --no-build found work: {done.stdout[-2000:]}")
    now = tree(project)
    names = sorted(set(now) | set(clean[state]))
    wrong = [name for name in names if now.get(name) != clean[state].get(name) and name not in unstable]
    if wrong:
        raise Failure(f"{len(wrong)} files are not those of a clean build: {wrong[:8]}")


def stamp(file):
    try:
        return file.stat().st_mtime_ns
    except FileNotFoundError:
        return None


def targets(exe):
    """The files that an aimed round waits for."""
    files = []
    for index in range(MODULES):
        files += [str(LIB / f"Kill/M{index}.olean"), str(IR / f"Kill/M{index}.c")]
        if exe:
            files.append(str(IR / f"Kill/M{index}.c.o.export"))
    if exe:
        files += [".lake/build/bin/killed"] * MODULES
    return files


def start_from(project, lake_dir, state):
    """The clean build of state A with the sources of `state`."""
    shutil.rmtree(project / ".lake", ignore_errors=True)
    shutil.copytree(lake_dir, project / ".lake")
    write_state(project, state)


def write_project(project, toolchain, exe):
    shutil.rmtree(project, ignore_errors=True)
    (project / "Kill").mkdir(parents=True)
    text = 'name = "kill"\ndefaultTargets = ["Kill"%s]\n\n[[lean_lib]]\nname = "Kill"\n'
    lakefile = text % (', "killed"' if exe else "")
    if exe:
        lakefile += '\n[[lean_exe]]\nname = "killed"\nroot = "Main"\n'
    (project / "lakefile.toml").write_text(lakefile)
    (project / "lean-toolchain").write_text(toolchain + "\n")
    write_state(project, "A")


def write_state(project, state):
    value = {"A": 1, "B": 2}[state]
    (project / "Kill/Base.lean").write_text(f"def base : Nat := {value}\n")
    for index in range(MODULES):
        below = f"Kill.M{index - CHAINS}" if index >= CHAINS else "Kill.Base"
        (project / f"Kill/M{index}.lean").write_text(
            f"import {below}\n\ndef m{index} : Nat := base + {value + index}\n\n"
            f"theorem m{index}_eq : m{index} = {2 * value + index} := rfl\n"
        )
    tops = "".join(f"import Kill.M{MODULES - 1 - chain}\n" for chain in range(CHAINS))
    (project / "Kill.lean").write_text(f"{tops}\ndef top : Nat := {value}\n")
    (project / "Main.lean").write_text(f'import Kill\n\ndef main : IO Unit := IO.println s!"{value} {{m{MODULES - 1}}}"\n')


def tree(project):
    root = project / ".lake" / "build"
    return {
        str(p.relative_to(root)): p.read_bytes()
        for p in root.rglob("*")
        if p.is_file() and not LEFT.search(p.name)
    }


def environment():
    env = dict(os.environ)
    env["ZAN_BUILD_ENGINE"] = "native"
    env["ZAN_OBJECT_CACHE"] = "0"
    return env


def run(args, cwd=None, check=True):
    done = subprocess.run(
        [str(arg) for arg in args], cwd=cwd, env=environment(), capture_output=True, text=True, timeout=900
    )
    if check and done.returncode != 0:
        sys.exit(f"{args} failed with {done.returncode}:\n{done.stdout}\n{done.stderr}")
    return done


if __name__ == "__main__":
    main()
