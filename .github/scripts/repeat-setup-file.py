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

With `--lake-b`, a second `lake` proxy, of another build of zan, takes turns
with the first and with the floor, so that the two builds are compared on the
same machine at the same time. Each answer of the second proxy has the same
checks. With `--split`, the proxies run with `ZAN_DEBUG_SETUP_FILE` set, the
script reads the time of each part of a native answer from their stderr, and
it fails if a run of a proxy gave no native answer. A run with a native answer
did not start Lake, so the 64 MB check is only for the other runs: zan can
use more for the closure of `import Mathlib`.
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

# The line of a native answer on stderr, with ZAN_DEBUG_SETUP_FILE set, and
# the line with the time of each part.
NATIVE_ANSWERED = "zan: setup-file: native: answered "
NATIVE_SPLIT = "zan: setup-file: native: split: "


def header(modules):
    imports = [
        {"importAll": False, "isExported": True, "isMeta": False, "module": m}
        for m in modules
    ]
    text = json.dumps({"imports": imports, "isModule": False}, separators=(",", ":"))
    return (text + "\n").encode()


def run(command, cwd, stdin_path, stderr=None):
    """Run `command` with `stdin_path` on stdin, and its stderr to the file
    `stderr` if one is given. Returns the wall time in seconds, the exit
    code, the stdout, and the rusage of the process."""
    if stderr is not None:
        stderr.seek(0)
        stderr.truncate()
    with open(stdin_path, "rb") as stdin:
        start = time.perf_counter()
        process = subprocess.Popen(command, cwd=cwd, stdin=stdin, stdout=subprocess.PIPE, stderr=stderr)
        stdout = process.stdout.read()
        _, status, usage = os.wait4(process.pid, 0)
        wall = time.perf_counter() - start
    process.stdout.close()
    process.returncode = os.waitstatus_to_exitcode(status)
    return wall, process.returncode, stdout, usage


def native_split(stderr):
    """The time of each part of the native answer in the file `stderr`, as
    a dict of milliseconds, or None if zan gave no native answer."""
    stderr.seek(0)
    lines = stderr.read().decode(errors="replace").splitlines()
    if not any(line.startswith(NATIVE_ANSWERED) for line in lines):
        return None
    parts = {}
    for line in lines:
        if line.startswith(NATIVE_SPLIT):
            for part in line[len(NATIVE_SPLIT):].split(", "):
                name, _, value = part.rpartition(" ")
                parts[name] = float(value)
    return parts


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
    proxies = [("zan", [args.lake])]
    if args.lake_b:
        proxies.append(("b", [args.lake_b]))
    with tempfile.NamedTemporaryFile(prefix="header-", suffix=".json", delete=False) as f:
        f.write(header(modules))
        stdin_path = f.name
    request = ["setup-file", file, "-"]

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
    # The first runs of a proxy run Lake and record its answer.
    for _, proxy in proxies:
        for _ in range(args.warmup):
            run(proxy + request, args.project, stdin_path)

    load_before = os.getloadavg()
    sides = [(side, proxy + request) for side, proxy in proxies] + [("floor", floor)]
    walls = {side: [] for side, _ in sides}
    cpus = {side: [] for side, _ in sides}
    peak = {side: 0 for side, _ in sides}
    with_lake = {side: 0 for side, _ in proxies}
    different = {side: 0 for side, _ in proxies}
    not_native = {side: 0 for side, _ in proxies}
    splits = {side: {} for side, _ in proxies}
    stderr = tempfile.TemporaryFile() if args.split else None
    for i in range(args.repeats):
        order = list(sides)
        if i % 2:
            order.reverse()
        for side, command in order:
            proxy = side != "floor"
            wall, code, stdout, usage = run(command, args.project, stdin_path, stderr if proxy else None)
            walls[side].append(wall)
            cpus[side].append(usage.ru_utime + usage.ru_stime)
            rss = usage.ru_maxrss * 1024
            peak[side] = max(peak[side], rss)
            if not proxy:
                continue
            different[side] += (code, stdout) != (lake_code, lake_out)
            if stderr is None:
                with_lake[side] += rss > LAKE_RSS
                continue
            # A native answer ends the run with no Lake, but it can use more
            # than LAKE_RSS for a large closure.
            parts = native_split(stderr)
            if parts is None:
                not_native[side] += 1
                with_lake[side] += rss > LAKE_RSS
            for name, value in (parts or {}).items():
                splits[side].setdefault(name, []).append(value)
    load_after = os.getloadavg()
    os.unlink(stdin_path)
    if stderr is not None:
        stderr.close()

    for side, _ in proxies:
        if with_lake[side]:
            errors.append(f"{file}: {with_lake[side]} of {args.repeats} runs of the proxy {side} started Lake")
        if different[side]:
            errors.append(f"{file}: {different[side]} of {args.repeats} answers of the proxy {side} are not the answer of Lake")
        if not_native[side]:
            errors.append(f"{file}: {not_native[side]} of {args.repeats} runs of the proxy {side} gave no native answer")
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
        "split_ms": {
            side: {name: quantile(values, 0.5) for name, values in parts.items()} for side, parts in splits.items() if parts
        },
        "errors": errors,
    }


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--zan", required=True, help="the zan binary, for its version")
    parser.add_argument("--lake", required=True, help="the lake proxy of zan")
    parser.add_argument("--zan-b", help="a second zan binary, for its version")
    parser.add_argument("--lake-b", help="the lake proxy of the second zan, in turns with the first")
    parser.add_argument("--split", action="store_true", help="read the time of each part of a native answer")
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
    if bool(args.zan_b) != bool(args.lake_b):
        parser.error("give --zan-b and --lake-b together")
    if args.split:
        os.environ["ZAN_DEBUG_SETUP_FILE"] = "1"
    version = subprocess.run([args.zan, "--version"], capture_output=True, text=True, check=True).stdout.strip()
    version_b = None
    if args.zan_b:
        version_b = subprocess.run([args.zan_b, "--version"], capture_output=True, text=True, check=True).stdout.strip()

    results = [measure(args, file, modules, [args.floor]) for file, modules in requests]
    errors = [error for result in results for error in result["errors"]]
    report = {
        "zan": version,
        "zan_b": version_b,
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
    if version_b:
        print(f"- zan b: {version_b}, in turns with zan")
    print(f"- {args.repeats} measured runs of each process for each request, after {args.warmup} runs of the proxy that are not measured; the proxy and `{args.floor}` take turns")
    print(f"- {os.cpu_count()} cores; wall time of the whole process, from the spawn to the wait")
    print()
    print("| request | answer | process | wall median | wall p95 | wall min | wall max | CPU median | CPU p95 | load before, after |")
    print("|---|---|---|---|---|---|---|---|---|---|")
    for r in results:
        name = f"`{r['file']}`: `import {' '.join(r['imports'])}`"
        size = f"{r['answer_bytes']:,} bytes, {r['modules']} modules"
        load = f"{r['load_before'][0]:.2f}, {r['load_after'][0]:.2f}"
        processes = [("zan", "`lake` proxy")]
        if version_b:
            processes.append(("b", "`lake` proxy b"))
        processes.append(("floor", f"`{args.floor}`"))
        for side, process in processes:
            w, c = r["wall_ms"][side], r["cpu_ms"][side]
            print(f"| {name} | {size} | {process} | {ms(w['median'])} | {ms(w['p95'])} | {ms(w['min'])} | {ms(w['max'])} | {ms(c['median'])} | {ms(c['p95'])} | {load} |")
    print()
    for r in results:
        lake = r["lake_wall_ms"]
        times = f", wall median {ms(lake['median'])} of {lake['n']} warm runs (min {ms(lake['min'])}, max {ms(lake['max'])})" if lake else ""
        print(f"- `{r['file']}`: Lake of the toolchain itself, peak RSS {r['lake_peak_rss_bytes'] / 1e6:.0f} MB{times}")
        for side, parts in r["split_ms"].items():
            text = ", ".join(f"{name} {value:.2f}" for name, value in parts.items())
            print(f"- `{r['file']}`: median of each part of the native answer of {side}, in ms: {text}")
    print("- On Linux a child starts with the peak RSS of this script, so the 64 MB check tells a run of Lake, but a small peak RSS is the script, not the process.")
    for error in errors:
        print(f"::error::{error}")
    return 1 if errors else 0


if __name__ == "__main__":
    sys.exit(main())
