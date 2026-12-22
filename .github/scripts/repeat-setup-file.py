"""Time `lake setup-file` requests of the editor many times (spec 13).

The language server starts `lake setup-file FILE -` for each file that the
editor opens, and gives the header of the file as JSON on stdin. For each
request in the list, the script sends the request to the `lake` proxy of zan
again and again, so that the proxy answers from its record, and runs
`/bin/true` in the same loop as the floor: the cost to start any process
from this script. The two take turns, so that a change of the load hits
both.

Each time is the wall time of the whole process, from before the spawn to
after the wait, as the language server sees it. The script also reads the
user and sys CPU and the peak resident set of each process from `wait4`.

Each request has its own reference answer from the Lake of the toolchain and
its own checks. The script also gives the wall time of Lake itself for the
request, the median of 5 runs after the first. Each of these fails the script:

- each answer of the proxy has the exit code and the stdout of Lake, byte
  for byte;
- no measured run of the proxy started Lake: Lake loads the Lean runtime and
  uses more than 64 MB, the proxy uses less than 20 MB from its record. On
  Linux a child starts with the peak resident set of this script (about
  20 MB), so the peak of a short process is the peak of the script.

Linux only. Usage:

    repeat-setup-file.py --zan ZAN_BIN/zan --lake ZAN_BIN/lake --real-lake LAKE \
        --project DIR --request Bench/Real.lean=Mathlib.Data.Real.Basic \
        --request Bench/All.lean=Mathlib [--repeats 200] [--warmup 5] [--out FILE]

A request is `FILE=MODULE[,MODULE]...`: the file and the modules that its
header imports.
"""

import argparse
import json
import math
import os
import platform
import subprocess
import sys
import tempfile
import time

# A run with a larger peak resident set started Lake.
LAKE_RSS = 64 << 20


def header(modules):
    imports = [
        {"importAll": False, "isExported": True, "isMeta": False, "module": m}
        for m in modules
    ]
    text = json.dumps({"imports": imports, "isModule": False}, separators=(",", ":"))
    return (text + "\n").encode()


def run(command, cwd, stdin_path):
    """Run `command` with `stdin_path` on stdin. Returns the wall time in
    seconds, the exit code, the stdout, and the rusage of the process."""
    with open(stdin_path, "rb") as stdin:
        start = time.perf_counter()
        process = subprocess.Popen(command, cwd=cwd, stdin=stdin, stdout=subprocess.PIPE)
        stdout = process.stdout.read()
        _, status, usage = os.wait4(process.pid, 0)
        wall = time.perf_counter() - start
    process.stdout.close()
    process.returncode = os.waitstatus_to_exitcode(status)
    return wall, process.returncode, stdout, usage


def quantile(values, q):
    """The nearest-rank quantile `q` of `values`."""
    ordered = sorted(values)
    return ordered[max(0, math.ceil(q * len(ordered)) - 1)]


def stats_ms(values):
    return {
        "n": len(values),
        "median": quantile(values, 0.5) * 1000,
        "p95": quantile(values, 0.95) * 1000,
        "min": min(values) * 1000,
        "max": max(values) * 1000,
    }


def ms(value):
    return f"{value:.2f} ms"


def modules_of(stdout):
    """The number of modules in `importArts` of an answer, or None."""
    try:
        return len(json.loads(stdout)["importArts"])
    except (ValueError, KeyError, TypeError):
        return None


def measure(args, file, modules, floor):
    """Measure one request. Returns its part of the report."""
    with tempfile.NamedTemporaryFile(prefix="header-", suffix=".json", delete=False) as f:
        f.write(header(modules))
        stdin_path = f.name
    request = ["setup-file", file, "-"]
    zan = [args.lake] + request

    _, lake_code, lake_out, lake_usage = run([args.real_lake] + request, args.project, stdin_path)
    errors = []
    if lake_code != 0:
        errors.append(f"{file}: Lake gave exit code {lake_code}")
    # Lake itself, warm after the first run, for the record.
    lake_walls = []
    for _ in range(args.lake_runs):
        wall, code, stdout, _ = run([args.real_lake] + request, args.project, stdin_path)
        lake_walls.append(wall)
        if (code, stdout) != (lake_code, lake_out):
            errors.append(f"{file}: Lake gave two different answers")
    # The first runs of the proxy run Lake and record its answer.
    for _ in range(args.warmup):
        run(zan, args.project, stdin_path)

    load_before = os.getloadavg()
    walls = {"zan": [], "floor": []}
    cpus = {"zan": [], "floor": []}
    peak = {"zan": 0, "floor": 0}
    with_lake = 0
    different = 0
    for i in range(args.repeats):
        order = [("zan", zan), ("floor", floor)]
        if i % 2:
            order.reverse()
        for side, command in order:
            wall, code, stdout, usage = run(command, args.project, stdin_path)
            walls[side].append(wall)
            cpus[side].append(usage.ru_utime + usage.ru_stime)
            rss = usage.ru_maxrss * 1024
            peak[side] = max(peak[side], rss)
            if side == "zan":
                with_lake += rss > LAKE_RSS
                different += (code, stdout) != (lake_code, lake_out)
    load_after = os.getloadavg()
    os.unlink(stdin_path)

    if with_lake:
        errors.append(f"{file}: {with_lake} of {args.repeats} runs of the proxy started Lake")
    if different:
        errors.append(f"{file}: {different} of {args.repeats} answers of the proxy are not the answer of Lake")
    return {
        "file": file,
        "imports": modules,
        "answer_bytes": len(lake_out),
        "modules": modules_of(lake_out),
        "load_before": load_before,
        "load_after": load_after,
        "lake_peak_rss_bytes": lake_usage.ru_maxrss * 1024,
        "lake_wall_ms": stats_ms(lake_walls) if lake_walls else None,
        "wall_ms": {side: stats_ms(values) for side, values in walls.items()},
        "cpu_ms": {side: stats_ms(values) for side, values in cpus.items()},
        "peak_rss_bytes": peak,
        "errors": errors,
    }


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--zan", required=True, help="the zan binary, for its version")
    parser.add_argument("--lake", required=True, help="the lake proxy of zan")
    parser.add_argument("--real-lake", required=True, help="the Lake of the toolchain")
    parser.add_argument("--project", required=True)
    parser.add_argument("--request", action="append", required=True, help="FILE=MODULE[,MODULE]...")
    parser.add_argument("--repeats", type=int, default=200)
    parser.add_argument("--warmup", type=int, default=5)
    parser.add_argument("--floor", default="/bin/true", help="the process of the floor")
    parser.add_argument("--lake-runs", type=int, default=5, help="runs of Lake itself, for its time")
    parser.add_argument("--out")
    args = parser.parse_args()

    requests = []
    for text in args.request:
        file, _, modules = text.partition("=")
        if not file or not modules:
            parser.error(f"bad request {text}")
        requests.append((file, modules.split(",")))
    version = subprocess.run([args.zan, "--version"], capture_output=True, text=True, check=True).stdout.strip()

    results = [measure(args, file, modules, [args.floor]) for file, modules in requests]
    errors = [error for result in results for error in result["errors"]]
    report = {
        "zan": version,
        "machine": {"cores": os.cpu_count(), "kernel": platform.release()},
        "repeats": args.repeats,
        "warmup": args.warmup,
        "floor": args.floor,
        "requests": results,
        "errors": errors,
    }
    if args.out:
        with open(args.out, "w") as f:
            json.dump(report, f, indent=2)
            f.write("\n")

    print("## `lake setup-file` requests, repeated")
    print()
    print(f"- zan: {version}")
    print(f"- {args.repeats} measured runs of each process for each request, after {args.warmup} runs of the proxy that are not measured; the proxy and `{args.floor}` take turns")
    print(f"- {os.cpu_count()} cores; wall time of the whole process, from the spawn to the wait")
    print()
    print("| request | answer | process | wall median | wall p95 | wall min | wall max | CPU median | CPU p95 | load before, after |")
    print("|---|---|---|---|---|---|---|---|---|---|")
    for r in results:
        name = f"`{r['file']}`: `import {' '.join(r['imports'])}`"
        size = f"{r['answer_bytes']:,} bytes, {r['modules']} modules"
        load = f"{r['load_before'][0]:.2f}, {r['load_after'][0]:.2f}"
        for side, process in [("zan", "`lake` proxy"), ("floor", f"`{args.floor}`")]:
            w, c = r["wall_ms"][side], r["cpu_ms"][side]
            print(f"| {name} | {size} | {process} | {ms(w['median'])} | {ms(w['p95'])} | {ms(w['min'])} | {ms(w['max'])} | {ms(c['median'])} | {ms(c['p95'])} | {load} |")
    print()
    for r in results:
        lake = r["lake_wall_ms"]
        times = f", wall median {ms(lake['median'])} of {lake['n']} warm runs (min {ms(lake['min'])}, max {ms(lake['max'])})" if lake else ""
        print(f"- `{r['file']}`: Lake of the toolchain itself, peak RSS {r['lake_peak_rss_bytes'] / 1e6:.0f} MB{times}")
    print("- On Linux a child starts with the peak RSS of this script, so the 64 MB check tells a run of Lake, but a small peak RSS is the script, not the process.")
    for error in errors:
        print(f"::error::{error}")
    return 1 if errors else 0


if __name__ == "__main__":
    sys.exit(main())
