"""Measure the Lean processes of `lake build` and of the engine of zan, with
and without `zan build -j N`.

Usage: python -I jobs.py ZAN PROJECT TAG WORK OUT [--interval MS]

PROJECT is one of:

- batteries: the repository of Batteries at TAG, with the target
  `Batteries`. Batteries has no tag v4.37.1, so the script takes v4.37.0
  and writes TAG in `lean-toolchain`.
- mathlib: a new project from `zan new --mathlib`, with the build files of
  Mathlib from `zan cache get`. Its library `Use` has 12 modules that
  import parts of Mathlib, so each `lean` maps large `.olean` files.
- chain: a library of 40 modules in one import chain, then 8 modules that
  import the end of the chain, and one module that imports these 8.
- pre: a library with `precompileModules`, a library that runs a function
  of it in `#eval`, and an executable. Lake does all builds of this
  project, also with the engine on.

The script builds the project from nothing eight times, at the same path
WORK/case, from a copy of the same tree:

- Lake: `lake build`, then `zan build -j N` with N = 1, 2 and 4. zan gives
  N to Lake as `LEAN_NUM_THREADS`.
- the engine: `ZAN_BUILD_ENGINE=native zan build`, then with `-j N`.

The first Lake build is the reference. For each build the script checks:

- the exit code is the same as the reference,
- each file of `.lake/build` is the same as in the reference, byte for
  byte, with the traces,
- `lake build --no-build` exits with 0 afterwards,
- the build stops within the time limit. A build that does not stop is a
  hang, and the script kills it.

While a build runs, the script reads /proc at each interval (default
200 ms) and finds all processes that the build started. It counts the
`lean` processes and reads their memory:

- RssAnon of /proc/PID/status: the private memory of the process. The
  `.olean` files are mapped from disk and shared, so they are not in it.
- Pss of /proc/PID/smaps_rollup: the private memory plus a share of each
  page that is shared, so that the sum over all processes counts each
  shared page once.

A process that runs for less than the interval can be missed. The script
runs only on Linux. It does not measure time.
"""

import argparse
import json
import os
import pathlib
import shutil
import signal
import subprocess
import sys
import threading

FALLBACK = "Lake does the build, not the engine of zan: "
TIME_LIMIT = 3600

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
    "theorem Use.b2 (n : ℕ) : 1 ≤ Use.b1 n := Use.b1_pos n\n",
    "Use/B3.lean": "import Use.B2\nimport Use.A2\n\n#eval Use.b1 5\n\ntheorem Use.b3 : 0 < Use.b1 3 := Use.b1_pos 3\n",
    "Use/B4.lean": "import Use.B3\n\ntheorem Use.b4 : 0 < Use.b1 4 := Use.b1_pos 4\n",
    "Use/C1.lean": "import Mathlib.Data.List.Basic\n\n"
    "def Use.c1 (l : List ℕ) : ℕ := l.length + 1\n\n"
    "theorem Use.c1_pos (l : List ℕ) : 0 < Use.c1 l := Nat.succ_pos _\n",
    "Use/C2.lean": "import Use.C1\nimport Mathlib.Logic.Function.Basic\n\n"
    "theorem Use.c2 (p q : Prop) (hp : p) (hq : q) : p ∧ q := ⟨hp, hq⟩\n",
    "Use/C3.lean": "import Use.C2\nimport Use.B4\nimport Use.A4\n\ntheorem Use.c3 : 0 < Use.c1 [] := Use.c1_pos []\n",
}

TARGETS = {"batteries": ["Batteries"], "mathlib": ["Use"], "chain": ["Chain"], "pre": []}


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("zan")
    parser.add_argument("project", choices=sorted(TARGETS))
    parser.add_argument("tag", choices=["v4.35.0", "v4.36.0", "v4.37.0", "v4.37.1", "v4.38.0-rc2"])
    parser.add_argument("work")
    parser.add_argument("out")
    parser.add_argument("--interval", type=int, default=200, help="milliseconds")
    args = parser.parse_args()
    if not sys.platform.startswith("linux"):
        sys.exit("the script reads /proc, so it runs only on Linux")
    zan = pathlib.Path(args.zan).resolve()
    work, out = pathlib.Path(args.work).resolve(), pathlib.Path(args.out).resolve()
    work.mkdir(parents=True, exist_ok=True)
    out.mkdir(parents=True, exist_ok=True)
    base, case = work / "base", work / "case"
    make(zan, args.project, args.tag, base)
    lake = pathlib.Path(run([zan, "toolchain", "which", "lake"], cwd=base).stdout.strip())
    targets = TARGETS[args.project]
    interval = args.interval / 1000

    rows = []
    reference = None
    for builder in ["Lake", "engine"]:
        for jobs in [None, 1, 2, 4]:
            remove(case)
            copy(base, case, args.project == "mathlib")
            if builder == "Lake" and jobs is None:
                command, env = [lake, "build", *targets], lake_env()
            else:
                command = [zan, "build", *([f"-j{jobs}"] if jobs else []), *targets]
                env = zan_env() if builder == "engine" else lake_env()
            row = {"builder": builder, "jobs": jobs or "default"}
            row.update(measure(command, case, env, interval, out / f"{builder}-{row['jobs']}.log"))
            files = build_files(case)
            if reference is None:
                reference = {"code": row["code"], "files": files}
            no_build = run([lake, "build", "--no-build", *targets], cwd=case, env=lake_env(), check=False)
            row["no-build"] = no_build.returncode
            row["differ"] = sorted(
                path for path in set(files) | set(reference["files"]) if files.get(path) != reference["files"].get(path)
            )
            row["files"] = len(files)
            row["problems"] = problems(row, reference["code"])
            print(json.dumps({k: v for k, v in row.items() if k != "differ"}), flush=True)
            rows.append(row)

    (out / "rows.json").write_text(json.dumps(rows, indent=1) + "\n")
    write_table(out / "table.md", args, rows)
    failed = [row for row in rows if row["problems"]]
    if failed:
        sys.exit(f"{len(failed)} of {len(rows)} builds have problems")


def problems(row, code):
    found = []
    if row["hang"]:
        found.append(f"no end after {TIME_LIMIT} s")
    if row["code"] != code:
        found.append(f"exit code {row['code']}, Lake {code}")
    if row["differ"]:
        found.append(f"{len(row['differ'])} files differ: {', '.join(row['differ'][:5])}")
    if code == 0 and row["no-build"] != 0:
        found.append(f"`lake build --no-build` exit code {row['no-build']}")
    return found


def measure(command, cwd, env, interval, log):
    """Run the build and sample its processes until it stops."""
    with open(log, "w") as file:
        child = subprocess.Popen(
            [str(arg) for arg in command], cwd=cwd, env=env, stdout=file, stderr=subprocess.STDOUT,
            start_new_session=True,
        )
        samples = []
        stop = threading.Event()

        def sample():
            while not stop.is_set():
                samples.append(snapshot(child.pid))
                stop.wait(interval)

        sampler = threading.Thread(target=sample)
        sampler.start()
        hang = False
        try:
            code = child.wait(timeout=TIME_LIMIT)
        except subprocess.TimeoutExpired:
            hang = True
            os.killpg(child.pid, signal.SIGKILL)
            code = child.wait()
        stop.set()
        sampler.join()
    text = log.read_text(errors="replace")
    fallback = next((line.split(FALLBACK, 1)[1] for line in text.splitlines() if FALLBACK in line), None)
    lean = [s["lean"] for s in samples]
    busy = [s for s in lean if s["count"] > 0]
    return {
        "code": code,
        "hang": hang,
        "fallback": fallback,
        "samples": len(samples),
        "peak lean": max((s["count"] for s in lean), default=0),
        "mean lean": round(sum(s["count"] for s in busy) / len(busy), 2) if busy else 0,
        "peak lean pss": max((s["pss"] for s in lean), default=0),
        "peak lean anon": max((s["anon"] for s in lean), default=0),
        "max one anon": max((s["max anon"] for s in lean), default=0),
        "peak all pss": max((s["all pss"] for s in samples), default=0),
        "peak driver pss": max((s["driver pss"] for s in samples), default=0),
    }


def snapshot(root):
    """The processes under `root` now, with their memory in KiB."""
    parents, names = {}, {}
    for entry in os.scandir("/proc"):
        if not entry.name.isdigit():
            continue
        try:
            stat = pathlib.Path(entry.path, "stat").read_text()
        except OSError:
            continue
        name, rest = stat[stat.index("(") + 1:stat.rindex(")")], stat[stat.rindex(")") + 2:].split()
        pid = int(entry.name)
        parents[pid], names[pid] = int(rest[1]), name
    tree = {root}
    grew = True
    while grew:
        grew = False
        for pid, parent in parents.items():
            if parent in tree and pid not in tree:
                tree.add(pid)
                grew = True
    lean = {"count": 0, "pss": 0, "anon": 0, "max anon": 0}
    result = {"lean": lean, "all pss": 0, "driver pss": 0}
    for pid in tree:
        pss, anon = memory(pid)
        result["all pss"] += pss
        if names.get(pid) == "lean":
            lean["count"] += 1
            lean["pss"] += pss
            lean["anon"] += anon
            lean["max anon"] = max(lean["max anon"], anon)
        elif names.get(pid) in ("lake", "zan"):
            result["driver pss"] += pss
    return result


def memory(pid):
    """Pss and RssAnon of a process in KiB, or 0 if it stopped."""
    pss = anon = 0
    try:
        for line in pathlib.Path(f"/proc/{pid}/smaps_rollup").read_text().splitlines():
            if line.startswith("Pss:"):
                pss = int(line.split()[1])
        for line in pathlib.Path(f"/proc/{pid}/status").read_text().splitlines():
            if line.startswith("RssAnon:"):
                anon = int(line.split()[1])
    except (OSError, ValueError, IndexError):
        pass
    return pss, anon


def mib(kib):
    return f"{kib / 1024:.0f}"


def write_table(path, args, rows):
    lines = [
        f"## {args.project} with Lean {args.tag}",
        "",
        f"Samples of /proc every {args.interval} ms. Memory in MiB. \"lean Pss\" is the sum of Pss over the "
        "`lean` processes at one sample, so a shared page counts once. \"lean private\" is the sum of RssAnon. "
        "\"one lean\" is the largest RssAnon of one `lean`. \"driver\" is the Pss of the `lake` and `zan` "
        "processes. Each column is the peak over the build.",
        "",
        "| builder | -j | who builds | exit | files | --no-build | peak lean | mean lean | lean Pss | "
        "lean private | one lean | all Pss | driver | problems |",
        "|---|---|---|---|---|---|---|---|---|---|---|---|---|---|",
    ]
    for row in rows:
        if row["builder"] == "Lake":
            who = "Lake"
        elif row["fallback"] is not None:
            who = f"Lake: {row['fallback']}"
        else:
            who = "engine"
        lines.append(
            f"| {row['builder']} | {row['jobs']} | {who} | {row['code']} | {row['files']} | {row['no-build']} | "
            f"{row['peak lean']} | {row['mean lean']} | {mib(row['peak lean pss'])} | {mib(row['peak lean anon'])} | "
            f"{mib(row['max one anon'])} | {mib(row['peak all pss'])} | {mib(row['peak driver pss'])} | "
            f"{'; '.join(row['problems']) or 'none'} |"
        )
    path.write_text("\n".join(lines) + "\n")


def run(args, cwd=None, env=None, check=True, timeout=TIME_LIMIT):
    """Run a command. With `check`, stop the script if it fails."""
    done = subprocess.run(
        [str(arg) for arg in args], cwd=cwd, env=env, capture_output=True, text=True, timeout=timeout
    )
    if check and done.returncode != 0:
        sys.exit(f"{args} failed with {done.returncode}:\n{done.stdout[-4000:]}\n{done.stderr[-4000:]}")
    return done


def lake_env():
    env = dict(os.environ)
    for name in ("ZAN_BUILD_ENGINE", "LEAN_NUM_THREADS", "ZAN_JOBS"):
        env.pop(name, None)
    return env


def zan_env():
    env = lake_env()
    env["ZAN_BUILD_ENGINE"] = "native"
    return env


def write(path, text):
    path.parent.mkdir(parents=True, exist_ok=True)
    with open(path, "w", newline="\n") as file:
        file.write(text)


def remove(path):
    if path.exists():
        shutil.rmtree(path)


def copy(base, case, link_packages):
    """Copy `base` to `case`. With `link_packages`, the packages are hard
    links: their build files come from the cache and no build writes them."""
    if not link_packages:
        shutil.copytree(base, case, symlinks=True)
        return
    packages = pathlib.Path(".lake") / "packages"
    shutil.copytree(base, case, symlinks=True,
                    ignore=lambda d, _: ["packages"] if pathlib.Path(d) == base / ".lake" else [])
    shutil.copytree(base / packages, case / packages, symlinks=True, copy_function=os.link)


def build_files(tree):
    """Each file of `.lake/build` of the root package, with its bytes."""
    root = tree / ".lake" / "build"
    return {path.relative_to(root).as_posix(): path.read_bytes() for path in sorted(root.rglob("*")) if path.is_file()}


def make(zan, project, tag, base):
    """Make the project in `base`, with its packages but no build."""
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
        for path in (base / "Use").glob("*.lean"):
            path.unlink()
        for name, text in USE_MODULES.items():
            write(base / name, text)
        run([zan, "cache", "get"], cwd=base)
    elif project == "batteries":
        upstream = "v4.37.0" if tag == "v4.37.1" else tag
        run(["git", "clone", "-q", "--depth", "1", "--branch", upstream,
             "https://github.com/leanprover-community/batteries", base])
    elif project == "chain":
        write(base / "lakefile.toml", 'name = "chain"\ndefaultTargets = ["Chain"]\n\n[[lean_lib]]\nname = "Chain"\n')
        for i in range(40):
            head = f"import Chain.C{i - 1}\n\n" if i else ""
            write(base / f"Chain/C{i}.lean", f"{head}theorem Chain.c{i} : {i} + 1 = {i + 1} := rfl\n")
        for i in range(8):
            write(base / f"Chain/W{i}.lean", f"import Chain.C39\n\ndef Chain.w{i} : Nat := {i}\n")
        write(base / "Chain.lean", "".join(f"import Chain.W{i}\n" for i in range(8)))
    else:
        write(base / "lakefile.toml",
              'name = "pre"\ndefaultTargets = ["App", "tool"]\n\n'
              '[[lean_lib]]\nname = "Pre"\nprecompileModules = true\n\n'
              '[[lean_lib]]\nname = "App"\n\n'
              '[[lean_exe]]\nname = "tool"\nroot = "Tool"\n')
        write(base / "Pre/A.lean", "def Pre.twice (n : Nat) : Nat := 2 * n\n")
        write(base / "Pre/B.lean", "import Pre.A\n\ndef Pre.four (n : Nat) : Nat := Pre.twice (Pre.twice n)\n")
        write(base / "Pre.lean", "import Pre.B\n")
        write(base / "App.lean", "import Pre\n\n#eval Pre.four 3\n")
        write(base / "Tool.lean", "import App\n\ndef main : IO Unit := IO.println (Pre.four 5)\n")
    if project != "mathlib":
        (base / "lean-toolchain").write_text(f"leanprover/lean4:{tag}\n")
        run([zan, "toolchain", "install", f"leanprover/lean4:{tag}"], cwd=base)
        lake = run([zan, "toolchain", "which", "lake"], cwd=base).stdout.strip()
        # Lake clones the packages and writes the manifest when it loads the
        # workspace.
        run([lake, "env", "true"], cwd=base, env=lake_env())
    if (base / ".lake" / "build").exists():
        sys.exit("Lake built something before the first build")


if __name__ == "__main__":
    main()
