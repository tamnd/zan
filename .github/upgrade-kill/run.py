"""Kill `zan upgrade mathlib` at many points of a real upgrade.

Usage: python3 -I run.py ZAN SHIM DISK OUT [--minutes N] [--seed N]

ZAN is a zan binary that is linked with glibc, and SHIM is shim.c as a
library. DISK is a directory on a btrfs file system, and OUT gets the files of
the results.

The project is a real Lean project that requires Mathlib v4.36.0, at a fixed
commit. The script makes its old state: the packages, the build files of
Mathlib, and a `lake build`. Then it runs `zan upgrade mathlib --to v4.37.1`
in a copy, which fills the store and gives the new state. One more full run
from the old state gives the times of the phases.

The store, the settings, the home directory and the project are in one btrfs
subvolume. Each round starts from a snapshot of it, at the same path, so all
rounds start from the same state and with a warm store.

A round starts the upgrade and kills it with SIGKILL: at a random time in a
phase of the measured run, or before a step of the file changes that the shim
counts. Some rounds kill zan only, so that its git or Lake goes on. The other
rounds kill the whole process group. Some rounds start with no toolchain
v4.37.1 in the store, so that the kill can hit its install.

After the kill, the script records the state of the files and the packages.
Then it runs two checks, each from the state of the kill:

- `zan sync` must give the old project or the new project: the lakefile, the
  manifest, `lean-toolchain`, and the commit of each package.
- The same `zan upgrade` must give the new project. Then `zan cache get` and
  `lake env lean` on a file with `import Mathlib.Order.Basic` must work.

The state also shows what a stopped run left in `.lake`: `plan`, `journal`,
`copies` (the old files of the journal), `temp` (new files that are not in
place, also of the plan and the report), `cache temp` (the same for the records
of the Mathlib cache), `aside` (old clones), `copy` (old clones to delete), `clone` (clones
that are not complete) and `kept` (clones that zan keeps for the user). The
plan, the journal, the new files and the old clones must be gone after each
check. The other directories do not change the project, so the script only
shows them.

The seed of the random times is fixed. The exit status is 0 only if the kill
hit zan in at least 20 rounds and in each phase, and if each of these rounds
passed both checks. A step of the setup that fails is an error too.
"""

import argparse
import concurrent.futures
import hashlib
import json
import os
import pathlib
import random
import shutil
import signal
import subprocess
import sys
import threading
import time

# This project has 11 modules, and it builds with both versions of Mathlib.
PROJECT = "https://github.com/felixpernegger/contestization"
COMMIT = "cdc5390e6b97e87b346fbb05dfb7015ccfcec2f0"
NEW = "v4.37.1"
FILES = ("lakefile.toml", "lake-manifest.json", "lean-toolchain")
LEAST = 20
PHASES = ("resolve", "toolchain", "journal", "manifest write", "checkout", "cache get", "lake build", "end")
# What a stopped run must not leave after the next run.
UNFINISHED = {"plan", "journal", "temp", "aside"}
UPGRADE = ("upgrade", "mathlib", "--to", NEW)
CHECK = """import Mathlib.Order.Basic

#eval IO.println s!"Lean {Lean.versionString}"

example {α : Type} [Preorder α] {a b : α} (h : a ≤ b) : ¬ b < a :=
  fun k => lt_irrefl _ (lt_of_lt_of_le k h)
"""


class Run:
    """The end of a command, with its lines and the time of each line."""

    def __init__(self, args, status, lines, events, seconds):
        self.args = args
        self.status = status
        self.lines = lines
        self.events = events
        self.seconds = seconds

    def text(self):
        return "\n".join(line for _, line in self.lines)


class Bench:
    """The project, the store and the snapshots on the btrfs disk."""

    def __init__(self, zan, shim, disk, out):
        self.shim = shim
        self.disk = disk
        self.out = out
        self.sessions = set()
        self.live = disk / "live"
        self.project = self.live / "project"
        self.bin = disk / "bin"
        self.bin.mkdir()
        shutil.copy(zan, self.bin / "zan")
        for name in ("lake", "lean"):
            (self.bin / name).symlink_to("zan")
        self.check = disk / "Check.lean"
        self.check.write_text(CHECK, encoding="utf-8")
        self.env = {
            "PATH": f"{self.bin}:/usr/local/bin:/usr/bin:/bin",
            "HOME": str(self.live / "home"),
            "ZAN_CACHE_DIR": str(self.live / "cache"),
            "ZAN_CONFIG_DIR": str(self.live / "config"),
            "LANG": "C.UTF-8",
            "GIT_TERMINAL_PROMPT": "0",
        }

    def subvolume(self, *args):
        subprocess.run(["btrfs", "subvolume", *map(str, args)], check=True, stdout=subprocess.DEVNULL)

    def snapshot(self, name):
        self.subvolume("snapshot", self.live, self.disk / name)

    def restore(self, name):
        self.stop_all()
        self.subvolume("delete", self.live)
        self.subvolume("snapshot", self.disk / name, self.live)

    def stop_all(self):
        """Kill each process that a round left."""
        for _ in range(50):
            found = False
            for proc in pathlib.Path("/proc").iterdir():
                if not proc.name.isdigit() or int(proc.name) == os.getpid():
                    continue
                try:
                    cwd = os.readlink(proc / "cwd")
                    ours = os.getsid(int(proc.name)) in self.sessions
                    if ours or cwd == str(self.live) or cwd.startswith(f"{self.live}/"):
                        os.kill(int(proc.name), signal.SIGKILL)
                        found = True
                except OSError:
                    continue
            if not found:
                return
            time.sleep(0.1)
        raise RuntimeError("a process in the live subvolume does not stop")

    def run(self, args, cwd=None, kill=None, log=None, limit=1200):
        """Run a command. `kill` is None, or a dict with `at` (seconds) or
        `step`, and `who` (`zan` or `group`)."""
        env = dict(self.env)
        log_path = self.disk / "shim.log"
        log_path.unlink(missing_ok=True)
        if args[0] == "zan":
            env["LD_PRELOAD"] = str(self.shim)
            env["SHIM_LOG"] = str(log_path)
            env["SHIM_ROOT"] = str(self.project)
            if kill and "step" in kill:
                env["SHIM_KILL_AT"] = str(kill["step"])
        start = time.monotonic()
        child = subprocess.Popen(
            [str(self.bin / args[0]) if (self.bin / args[0]).exists() else args[0], *args[1:]],
            cwd=cwd or self.project,
            env=env,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            start_new_session=True,
        )
        self.sessions.add(child.pid)
        lines = []

        def read():
            for raw in child.stdout:
                lines.append((time.monotonic() - start, raw.decode("utf-8", "replace").rstrip()))

        reader = threading.Thread(target=read, daemon=True)
        reader.start()
        status = None
        if kill and "at" in kill:
            try:
                status = child.wait(max(0, kill["at"] - (time.monotonic() - start)))
            except subprocess.TimeoutExpired:
                if kill["who"] == "group":
                    os.killpg(child.pid, signal.SIGKILL)
                else:
                    child.kill()
        try:
            status = child.wait(limit)
        except subprocess.TimeoutExpired:
            os.killpg(child.pid, signal.SIGKILL)
            child.wait()
            status = "timeout"
        seconds = time.monotonic() - start
        if kill and "step" in kill and kill["who"] == "group":
            try:
                os.killpg(child.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
        reader.join(1 if kill else 30)
        events = []
        if log_path.exists():
            for raw in log_path.read_text(encoding="utf-8", errors="replace").splitlines():
                at, step, kind, a, b = raw.split("\t", 4)
                a, b = (p.replace(f"{self.project}/", "") for p in (a, b))
                events.append((float(at) - start, int(step), kind, a, b))
        done = Run(args, status, list(lines), events, seconds)
        if log:
            write_log(self.out / f"{log}.log", args, done)
        return done

    def check_lean(self, log, cwd=None):
        """Run Lean on the check file. Give its output, and if it is right."""
        lean = self.run(["lake", "env", "lean", str(self.check)], cwd=cwd, log=log)
        return lean, lean.status == 0 and lean.text() == f"Lean {NEW[1:]}"

    def need(self, args, log, cwd=None):
        done = self.run(args, cwd=cwd, log=log)
        if done.status != 0:
            print(done.text())
            raise RuntimeError(f"{' '.join(args)} failed with {done.status}")
        return done


def write_log(path, args, done):
    """Write the output and the steps of a run, in the order of time."""
    rows = [(at, f"  {line}") for at, line in done.lines]
    rows += [(at, f"# {step or ''} {kind} {a} {b}") for at, step, kind, a, b in done.events]
    rows.sort(key=lambda row: row[0])
    text = [f"$ {' '.join(args)}", *(f"{at:9.3f} {line}" for at, line in rows)]
    text.append(f"exit status {done.status} after {done.seconds:.3f} s")
    path.write_text("\n".join(text) + "\n", encoding="utf-8")


def git(directory, *args):
    done = subprocess.run(
        ["git", "-C", str(directory), *args], capture_output=True, text=True, check=False
    )
    return done.stdout if done.returncode == 0 else None


def packages_of(manifest):
    """The packages directory and the commit of each package."""
    data = json.loads(manifest)
    return {p["name"]: p["rev"] for p in data["packages"] if p["type"] == "git"}


def package_state(directory):
    """The commit of a clone, and a hash of `git status` if it is not clean."""
    if not directory.is_dir():
        return "missing", ""
    if not (directory / ".git").exists():
        return "no clone", ""
    head = git(directory, "rev-parse", "HEAD")
    status = git(directory, "status", "--porcelain")
    if head is None or status is None:
        return "broken", ""
    return head.strip(), status.strip()


def read_state(project):
    """The files, the packages and the rests of a stopped run."""
    files = {}
    for name in FILES:
        path = project / name
        files[name] = hashlib.sha256(path.read_bytes()).hexdigest() if path.exists() else "missing"
    packages = project / ".lake" / "packages"
    names = sorted(p.name for p in packages.iterdir()) if packages.is_dir() else []
    clones = [n for n in names if ".zan-" not in n]
    with concurrent.futures.ThreadPoolExecutor(8) as pool:
        states = dict(zip(clones, pool.map(lambda n: package_state(packages / n), clones)))
    rests = [n.split("-")[1] if n.startswith(".zan-") else "clone" for n in names if ".zan-" in n]
    zan = project / ".lake" / "zan"
    if (zan / "update.plan").exists():
        rests.append("plan")
    if (zan / "upgrade" / "journal.json").exists():
        rests.append("journal")
    elif (zan / "upgrade").is_dir() and any((zan / "upgrade").iterdir()):
        rests.append("copies")
    if (zan / "kept").is_dir():
        rests.append("kept")
    rests += ["temp" for name in project.iterdir() if name.name.endswith(".zan-update")]
    # zan writes a file in .lake/zan first as `.NAME.PID-N.tmp`.
    for name in zan.glob(".*.tmp") if zan.is_dir() else ():
        ours = name.name.startswith((".update.plan.", ".upgrade-report.json."))
        rests.append("temp" if ours else "cache temp")
    return {"files": files, "packages": states, "rests": sorted(set(rests))}


class Judge:
    """Say if a state is the old project, the new project or a mix."""

    def __init__(self, old, new):
        self.old = old
        self.new = new

    def files(self, state):
        kinds = []
        for name in FILES:
            now = state["files"][name]
            kinds.append(
                "new" if now == self.new["files"][name]
                else "old" if now == self.old["files"][name]
                else "other"
            )
        return kinds

    def packages(self, state):
        """The number of packages in each state. A package with the same
        commit in both projects does not count."""
        count = {}
        for name in sorted(set(self.old["packages"]) | set(self.new["packages"]) | set(state["packages"])):
            absent = ("missing", "")
            now = state["packages"].get(name, absent)
            was = self.old["packages"].get(name, absent)
            will = self.new["packages"].get(name, absent)
            if was == will == now:
                continue
            kind = (
                "new" if now == will
                else "old" if now == was
                else "missing" if now[0] == "missing"
                else "changed" if now[0] in (was[0], will[0])
                else "other"
            )
            count[kind] = count.get(kind, 0) + 1
        return count

    def whole(self, state):
        files = set(self.files(state))
        packages = set(self.packages(state))
        both = files | packages
        return both.pop() if len(both) == 1 and both <= {"old", "new"} else "mix"

    def show(self, state):
        files = self.files(state)
        first = files[0] if len(set(files)) == 1 else "/".join(files)
        packages = self.packages(state)
        second = next(iter(packages)) if len(packages) == 1 else " ".join(
            f"{number} {kind}" for kind, number in sorted(packages.items())
        )
        rests = f" ({', '.join(state['rests'])})" if state["rests"] else ""
        return f"files {first}, packages {second or 'same'}{rests}"


def phase_starts(done):
    """The start of each phase of an upgrade."""
    starts = [(0.0, "resolve")]

    def add(at, name):
        if name not in (phase for _, phase in starts):
            starts.append((at, name))

    rows = [(at, "line", line, "") for at, line in done.lines]
    rows += [(at, kind, a, b) for at, _, kind, a, b in done.events]
    for at, kind, a, b in sorted(rows, key=lambda row: row[0]):
        if kind == "line" and "installing leanprover/lean4:" in a:
            add(at, "toolchain")
        elif kind == "rename" and b.startswith(".lake/zan/upgrade/"):
            add(at, "journal")
        elif kind == "rename" and b == ".lake/zan/update.plan":
            add(at, "manifest write")
        elif kind == "rename" and ".zan-aside-" in b:
            add(at, "checkout")
        elif kind == "line" and a.startswith("Checked out ") and "--no-build" not in done.args:
            add(at, "cache get")
        elif kind == "line" and a.startswith("Running `lake build`"):
            add(at, "lake build")
        elif (
            kind == "unlink"
            and a.startswith(".lake/zan/upgrade/")
            and starts[-1][1] in ("checkout", "lake build")
        ):
            add(at, "end")
    return starts


def setup(bench):
    """Make the old project and fill the store. Give the judge."""
    bench.subvolume("create", bench.live)
    for name in ("home", "cache", "config"):
        (bench.live / name).mkdir()
    bench.project.mkdir()
    for args in (["init", "-q"], ["fetch", "-q", "--depth", "1", PROJECT, COMMIT], ["checkout", "-q", "FETCH_HEAD"]):
        subprocess.run(["git", "-C", str(bench.project), *args], check=True)
    before = {name: (bench.project / name).read_bytes() for name in FILES}
    bench.need(["zan", "sync"], "setup-sync")
    bench.need(["zan", "cache", "get"], "setup-cache")
    bench.need(["zan", "build"], "setup-build")
    if before != {name: (bench.project / name).read_bytes() for name in FILES}:
        raise RuntimeError("the setup changed a file of the project")
    old = read_state(bench.project)
    copy = bench.live / "copy"
    subprocess.run(["cp", "-a", "--reflink=always", str(bench.project), str(copy)], check=True)
    cold = bench.need(["zan", *UPGRADE], "setup-upgrade", cwd=copy)
    print(f"The first upgrade, with a cold store, took {cold.seconds:.1f} s")
    lean, right = bench.check_lean("setup-lean", cwd=copy)
    if not right:
        raise RuntimeError(f"the check file fails in the new project: {lean.text()}")
    new = read_state(copy)
    manifest = json.loads((copy / "lake-manifest.json").read_text(encoding="utf-8"))
    mathlib = next(p for p in manifest["packages"] if p["name"] == "mathlib")
    toolchain = (copy / "lean-toolchain").read_text(encoding="utf-8").strip()
    if mathlib["inputRev"] != NEW or toolchain != f"leanprover/lean4:{NEW}":
        raise RuntimeError("the upgrade did not give the new Mathlib and the new toolchain")
    for name, rev in packages_of(json.dumps(manifest)).items():
        if new["packages"].get(name) != (rev, ""):
            raise RuntimeError(f"the clone of {name} is not at its pin and clean")
    if new["rests"] or old["rests"]:
        raise RuntimeError(f"a complete run left {old['rests']} {new['rests']}")
    shutil.rmtree(copy)
    os.sync()
    bench.snapshot("warm")
    bench.need(["zan", "toolchain", "uninstall", f"leanprover/lean4:{NEW}"], "setup-uninstall")
    bench.snapshot("no-toolchain")
    return Judge(old, new)


def phase_at(done, at):
    """The phase of an upgrade at a time, or at the end of a killed run."""
    return [name for start, name in phase_starts(done) if start <= at][-1]


def show_phases(name, done):
    print(f"\nA full upgrade, {name}: {done.seconds:.1f} s")
    for start, end, phase in spans(done):
        print(f"  {phase:15} {start:8.3f} to {end:8.3f} s")


def spans(done):
    """The start, the end and the name of each phase."""
    starts = phase_starts(done)
    ends = [at for at, _ in starts[1:]] + [done.seconds]
    return [(at, end, phase) for (at, phase), end in zip(starts, ends)]


def choose_points(full, seed):
    """The kills of all rounds: the snapshot, the extra options, and the time
    or the step of the kill."""
    pick = random.Random(seed)
    points = []

    def times(base, phase, number, extra=()):
        for start, end, name in spans(full[base]):
            if name == phase:
                for part in range(number):
                    # One random time in each of `number` equal parts.
                    at = start + (part + pick.random()) * (end - start) / number
                    points.append({"base": base, "extra": extra, "at": at})

    def steps(base, chosen, extra=()):
        points.extend({"base": base, "extra": extra, "step": step} for step in chosen)

    def numbers(run, phases):
        return [s for at, s, _, _, _ in run.events if s and phase_at(run, at) in phases]

    warm = full["warm"]
    times("warm", "resolve", 2)
    steps("warm", [pick.choice(numbers(warm, {"journal"})[:-1])])
    # The rename of journal.json, and each step of the write of the files.
    steps("warm", numbers(warm, {"journal"})[-1:] + numbers(warm, {"manifest write"}))
    checkout = numbers(warm, {"checkout"})
    steps("warm", [checkout[0], *sorted(pick.sample(checkout[1:], 3))])
    times("warm", "checkout", 2)
    times("warm", "cache get", 3)
    times("warm", "lake build", 2)
    # Before the journal goes, and after it.
    steps("warm", numbers(warm, {"end"})[:2])
    times("no-toolchain", "toolchain", 3)
    # With --no-build, the last step writes the report of the upgrade.
    checkout = numbers(full["no-build"], {"checkout"}) + numbers(full["no-build"], {"end"})[-1:]
    steps("warm", sorted(pick.sample(checkout, 3)), ("--no-build",))
    for number, point in enumerate(points):
        point["who"] = ("zan", "group")[number % 2]
    return points


def kill_round(bench, judge, number, point):
    """One kill and its two checks. Give the row of the table."""
    bench.restore(point["base"])
    command = ["zan", *UPGRADE, *point["extra"]]
    log = f"round-{number:02}"
    done = bench.run(command, kill=point, log=f"{log}-kill")
    # The shim writes the line of a step before it kills zan there.
    hit = done.status == -signal.SIGKILL and (
        "at" in point or any(event[1] == point["step"] for event in done.events)
    )
    killed = read_state(bench.project)
    if (bench.disk / "killed").exists():
        bench.subvolume("delete", bench.disk / "killed")
    bench.snapshot("killed")
    problems = []

    # The first check starts at once: with a kill of zan only, its git or
    # Lake can still run.
    again = bench.run(command, log=f"{log}-again")
    after = read_state(bench.project)
    if again.status != 0:
        problems.append(f"the second upgrade failed with {again.status}")
    if not hit:
        problems.append(f"the kill did not hit zan, which ended with {done.status}")
    if judge.whole(after) != "new" or UNFINISHED & set(after["rests"]):
        problems.append(f"after the second upgrade: {judge.show(after)}")
    get = bench.run(["zan", "cache", "get"], log=f"{log}-cache")
    if get.status != 0:
        problems.append(f"zan cache get failed with {get.status}")
    lean, right = bench.check_lean(f"{log}-lean")
    if not right:
        problems.append(f"lake env lean gave {lean.status}: {lean.text()[:200]}")

    bench.restore("killed")
    sync = bench.run(["zan", "sync"], log=f"{log}-sync")
    synced = read_state(bench.project)
    if sync.status != 0:
        problems.append(f"zan sync failed with {sync.status}")
    if judge.whole(synced) == "mix" or UNFINISHED & set(synced["rests"]):
        problems.append(f"after zan sync: {judge.show(synced)}")
    return {
        "round": number,
        "hit": hit,
        "start": point["base"],
        "command": " ".join(command),
        "who": point["who"],
        "step": point.get("step"),
        "seconds": round(done.seconds, 3),
        "phase": phase_at(done, done.seconds),
        "killed": judge.show(killed),
        "sync": judge.show(synced),
        "again": judge.show(after),
        "again_seconds": round(again.seconds, 1),
        "lean": lean.text()[:80],
        "problems": problems,
    }


def parts(shown):
    """The state of the manifest and of the packages in a text of `show`."""
    files, packages = shown.split(" (")[0].removeprefix("files ").split(", packages ")
    kinds = files.split("/")
    return kinds[FILES.index("lake-manifest.json")] if len(kinds) > 1 else files, packages


def phase_table(rows):
    """One line for each phase, with the rounds that hit it. The hashes of
    the manifest and the commits of the packages come from the reference
    projects: the new one after the upgrade, and the old or the new one after
    `zan sync`."""
    head = ("Phase", "Kills that hit", "State after the kill", "The same upgrade again",
            "`zan sync` in place of it", "Manifest SHA-256 as in the reference",
            "Checkouts at the commits of the reference, and clean")
    lines = ["| " + " | ".join(head) + " |", "|" + " --- |" * len(head)]
    groups = {}
    for row in rows:
        if row["hit"]:
            groups.setdefault((row["phase"], "--no-build" in row["command"]), []).append(row)

    def count(texts):
        texts = list(texts)
        return "; ".join(f"{texts.count(text)}: {text}" for text in dict.fromkeys(texts))

    for (phase, no_build), group in sorted(groups.items(), key=lambda g: (g[0][1], PHASES.index(g[0][0]))):
        number = len(group)
        checks = []
        for part in (0, 1):
            again = sum(parts(row["again"])[part] == "new" for row in group)
            # The two parts of the project must be of the same reference.
            sync = sum(
                parts(row["sync"])[part] in ("old", "new") and len(set(parts(row["sync"]))) == 1
                for row in group
            )
            checks.append(f"upgrade {again} of {number}, sync {sync} of {number}")
        cells = (phase + (", --no-build" if no_build else ""), str(number),
                 count(row["killed"] for row in group), count(row["again"] for row in group),
                 count(row["sync"] for row in group), *checks)
        lines.append("| " + " | ".join(cells) + " |")
    return "\n".join(lines)


def table(rows):
    head = ("Round", "Kill at", "Phase", "Killed", "State after the kill", "After zan sync",
            "After the second upgrade", "lake env lean", "Result")
    lines = ["| " + " | ".join(head) + " |", "|" + " --- |" * len(head)]
    for row in rows:
        at = f"{row['seconds']:.3f} s"
        if row["step"]:
            at += f" (step {row['step']})"
        phase = row["phase"]
        if row["start"] != "warm":
            phase += ", toolchain not in the store"
        if "--no-build" in row["command"]:
            phase += ", --no-build"
        cells = (str(row["round"]), at, phase, row["who"], row["killed"], row["sync"],
                 f"{row['again']}, {row['again_seconds']} s", row["lean"].replace("\n", " "),
                 "; ".join(row["problems"]).replace("\n", " ") or "ok")
        lines.append("| " + " | ".join(cell.replace("|", "\\|") for cell in cells) + " |")
    return "\n".join(lines)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("zan", type=pathlib.Path)
    parser.add_argument("shim", type=pathlib.Path)
    parser.add_argument("disk", type=pathlib.Path)
    parser.add_argument("out", type=pathlib.Path)
    parser.add_argument("--minutes", type=float, default=76)
    parser.add_argument("--seed", type=int, default=20261223)
    args = parser.parse_args()
    start = time.monotonic()
    args.out.mkdir(parents=True, exist_ok=True)
    bench = Bench(args.zan.resolve(), args.shim.resolve(), args.disk.resolve(), args.out.resolve())
    judge = setup(bench)
    full = {}
    for name, base, extra in (
        ("warm", "warm", ()),
        ("no-toolchain", "no-toolchain", ()),
        ("no-build", "warm", ("--no-build",)),
    ):
        bench.restore(base)
        full[name] = bench.need(["zan", *UPGRADE, *extra], f"full-{name}")
        state = read_state(bench.project)
        if judge.whole(state) != "new":
            raise RuntimeError(f"a full upgrade gave {judge.show(state)}")
        show_phases(name, full[name])
    points = choose_points(full, args.seed)
    print(f"\n{len(points)} kills, seed {args.seed}")
    rows = []
    end = start + args.minutes * 60
    for number, point in enumerate(points, 1):
        if time.monotonic() > end:
            print(f"The time is over: {len(points) - len(rows)} rounds did not run")
            break
        row = kill_round(bench, judge, number, point)
        rows.append(row)
        print(json.dumps(row), flush=True)
        (bench.out / "rounds.json").write_text(json.dumps(rows, indent=1) + "\n", encoding="utf-8")
    hits = [row for row in rows if row["hit"]]
    failed = [row["round"] for row in hits if row["problems"]]
    missing = [phase for phase in PHASES if phase not in {row["phase"] for row in hits}]
    text = f"{len(points)} kills planned, {len(rows)} ran, {len(hits)} hit zan, {len(failed)} failed\n"
    if missing:
        text += f"\nNo kill hit these phases: {', '.join(missing)}\n"
    for name, state in (("old", judge.old), ("new", judge.new)):
        text += f"\nThe {name} project: {len(state['packages'])} packages, " + ", ".join(
            f"{file} {digest[:16]}" for file, digest in state["files"].items()
        ) + "\n"
    text += f"\n{phase_table(rows)}\n\n{table(rows)}\n"
    (bench.out / "table.md").write_text(text, encoding="utf-8")
    print(f"\n{text}")
    if failed or missing or len(hits) < LEAST:
        print(f"::error::{len(hits)} kills hit zan (at least {LEAST} must), "
              f"rounds with a problem: {failed or 'none'}, phases with no kill: {missing or 'none'}")
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
