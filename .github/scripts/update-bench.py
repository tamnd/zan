"""Time `zan update` and `lake update` on a Mathlib project, cold and warm.

Each tool gets a copy of the project of its own. A cold run starts from the
lakefile, `lean-toolchain` and `lake-manifest.json` only, with no `.lake`
folder, and zan also gets an empty store (`ZAN_CACHE_DIR`). A warm run
follows the cold run of the same tool in the same copy, and so has nothing
to do. `MATHLIB_NO_CACHE_ON_UPDATE=1` stops the cache download of Mathlib
after `lake update`, so both tools only update.

The order of the tools turns by one on each round, so that with as many
rounds as tools, each tool runs once in each place. The load average
before each run is next to its time. The script compares the
`lake-manifest.json` of each run with the file of the cold Lake run of the
same round, byte for byte.

Linux only. Usage:

    python3 -I update-bench.py --project DIR --lake LAKE \
        --zan NAME=ZAN [--zan NAME=ZAN ...] [--runs 3] [--out update.json]

`--project` holds the files of a project that Lake or zan made. The script
writes a Markdown report to stdout. The numbers of one runner are not a
claim: for that, run each order on a quiet machine more than once.
"""

import argparse
import json
import os
import shutil
import statistics
import subprocess
import sys
import tempfile
import time

FILES = ("lakefile.toml", "lakefile.lean", "lean-toolchain", "lake-manifest.json")


def log(message):
    print(message, file=sys.stderr, flush=True)


def load():
    with open("/proc/loadavg") as f:
        return float(f.read().split()[0])


def fresh(src, dst):
    """Make `dst` again with the project files of `src` only."""
    shutil.rmtree(dst, ignore_errors=True)
    os.makedirs(dst)
    for name in FILES:
        path = os.path.join(src, name)
        if os.path.exists(path):
            shutil.copy2(path, dst)


def run(cmd, cwd, env):
    """Run `cmd` and give its wall time in ms, its exit code and its output."""
    before = load()
    start = time.monotonic()
    done = subprocess.run(cmd, cwd=cwd, env=env, stdin=subprocess.DEVNULL,
                          stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
    ms = (time.monotonic() - start) * 1000
    return {"ms": round(ms), "code": done.returncode, "load": before,
            "output": done.stdout.decode(errors="replace")[-4000:]}


def manifest(dir):
    with open(os.path.join(dir, "lake-manifest.json"), "rb") as f:
        return f.read()


def main():
    p = argparse.ArgumentParser()
    p.add_argument("--project", required=True)
    p.add_argument("--lake", required=True)
    p.add_argument("--zan", action="append", default=[], required=True)
    p.add_argument("--runs", type=int, default=3)
    p.add_argument("--out")
    a = p.parse_args()

    tools = [("lake", [a.lake, "update"])]
    for spec in a.zan:
        name, _, path = spec.partition("=")
        tools.append((name, [path, "update"]))
    work = tempfile.mkdtemp(prefix="update-bench-")
    env = dict(os.environ, MATHLIB_NO_CACHE_ON_UPDATE="1")
    results = []
    for round in range(a.runs):
        turn = round % len(tools)
        order = tools[turn:] + tools[:turn]
        mine = []
        for name, cmd in order:
            dir = os.path.join(work, name)
            cache = os.path.join(work, f"{name}-cache")
            shutil.rmtree(cache, ignore_errors=True)
            fresh(a.project, dir)
            tool_env = dict(env, ZAN_CACHE_DIR=cache)
            for kind in ("cold", "warm"):
                r = run(cmd, dir, tool_env)
                r.update(round=round + 1, tool=name, kind=kind)
                mine.append((r, manifest(dir)))
                log(f"round {round + 1} {name} {kind}: {r['ms']} ms, exit {r['code']}, "
                    f"load {r['load']:.2f}")
            shutil.rmtree(cache, ignore_errors=True)
            shutil.rmtree(dir, ignore_errors=True)
        # The cold Lake run is the reference for the manifests of the round.
        reference = next(m for r, m in mine if r["tool"] == "lake" and r["kind"] == "cold")
        for r, m in mine:
            r["same"] = m == reference
            results.append(r)
    shutil.rmtree(work, ignore_errors=True)

    print("## Update")
    print()
    print("Each run: wall time, load average before the run. `different`: the "
          "manifest is not the one of the cold Lake run.")
    print()
    print("| tool | kind | median | runs |")
    print("|---|---|---|---|")
    bad = False
    for name, _ in tools:
        for kind in ("cold", "warm"):
            rs = [r for r in results if r["tool"] == name and r["kind"] == kind]
            cells = []
            for r in rs:
                note = "" if r["code"] == 0 else f" exit {r['code']}"
                note += "" if r["same"] else " different"
                cells.append(f"{r['ms'] / 1000:.2f} s ({r['load']:.2f}){note}")
                bad |= r["code"] != 0 or not r["same"]
            median = statistics.median(r["ms"] for r in rs) / 1000
            print(f"| {name} | {kind} | {median:.2f} s | {', '.join(cells)} |")
    print()
    if a.out:
        with open(a.out, "w") as f:
            json.dump({"runs": a.runs, "results": results}, f, indent=1)
    for r in results:
        if r["code"] != 0:
            log(f"round {r['round']} {r['tool']} {r['kind']} failed:\n{r['output']}")
    sys.exit(1 if bad else 0)


if __name__ == "__main__":
    main()
