"""Time one `lake setup-file` request of the editor many times (spec 13).

The language server starts `lake setup-file FILE -` for each file that the
editor opens, and gives the header of the file as JSON on stdin. The script
sends the same request to the `lake` proxy of zan again and again, so that
the proxy answers from its record, and runs `/bin/true` in the same loop as
the floor: the cost to start any process from this script. The two take
turns, so that a change of the load hits both.

Each time is the wall time of the whole process, from before the spawn to
after the wait, as the language server sees it. The script also reads the
user and sys CPU and the peak resident set of each process from `wait4`.

Checks, each of which fails the script:

- each answer of the proxy has the exit code and the stdout of the Lake of
  the toolchain, byte for byte;
- no measured run of the proxy started Lake: Lake loads the Lean runtime and
  uses more than 64 MB, the proxy uses less than 20 MB from its record. On
  Linux a child starts with the peak resident set of this script (about
  20 MB), so the peak of a short process is the peak of the script.

Linux only. Usage:

    repeat-setup-file.py --lake ZAN_BIN/lake --real-lake LAKE --project DIR \
        --file Bench/Real.lean --module Mathlib.Data.Real.Basic \
        [--repeats 200] [--warmup 5] [--out FILE]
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


def stats(values):
    return {
        "n": len(values),
        "median": quantile(values, 0.5),
        "p95": quantile(values, 0.95),
        "min": min(values),
        "max": max(values),
    }


def ms(seconds):
    return f"{seconds * 1000:.2f} ms"


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--lake", required=True, help="the lake proxy of zan")
    parser.add_argument("--real-lake", required=True, help="the Lake of the toolchain")
    parser.add_argument("--project", required=True)
    parser.add_argument("--file", required=True)
    parser.add_argument("--module", action="append", required=True, help="an import of the file")
    parser.add_argument("--repeats", type=int, default=200)
    parser.add_argument("--warmup", type=int, default=5)
    parser.add_argument("--floor", default="/bin/true", help="the process of the floor")
    parser.add_argument("--out")
    args = parser.parse_args()

    with tempfile.NamedTemporaryFile(prefix="header-", suffix=".json", delete=False) as f:
        f.write(header(args.module))
        stdin_path = f.name
    request = ["setup-file", args.file, "-"]
    zan = [args.lake] + request
    floor = [args.floor]

    _, lake_code, lake_out, lake_usage = run([args.real_lake] + request, args.project, stdin_path)
    errors = []
    if lake_code != 0:
        errors.append(f"Lake gave exit code {lake_code}")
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
        errors.append(f"{with_lake} of {args.repeats} runs of the proxy started Lake")
    if different:
        errors.append(f"{different} of {args.repeats} answers of the proxy are not the answer of Lake")

    report = {
        "request": {"file": args.file, "modules": args.module, "stdout_bytes": len(lake_out)},
        "machine": {
            "cores": os.cpu_count(),
            "kernel": platform.release(),
            "load_before": load_before,
            "load_after": load_after,
        },
        "repeats": args.repeats,
        "warmup": args.warmup,
        "lake_peak_rss_bytes": lake_usage.ru_maxrss * 1024,
        "wall_ms": {side: {k: v * 1000 if k != "n" else v for k, v in stats(values).items()} for side, values in walls.items()},
        "cpu_ms": {side: {k: v * 1000 if k != "n" else v for k, v in stats(values).items()} for side, values in cpus.items()},
        "peak_rss_bytes": peak,
        "errors": errors,
    }
    if args.out:
        with open(args.out, "w") as f:
            json.dump(report, f, indent=2)
            f.write("\n")

    zan_wall, floor_wall = stats(walls["zan"]), stats(walls["floor"])
    zan_cpu, floor_cpu = stats(cpus["zan"]), stats(cpus["floor"])
    print("## One `lake setup-file` request, repeated")
    print()
    print(f"- request: `lake setup-file {args.file} -` with the header of `import {' '.join(args.module)}` on stdin ({len(lake_out)} bytes of answer)")
    print(f"- {args.repeats} measured runs of each, after {args.warmup} runs of the proxy that are not measured; the proxy and `{args.floor}` take turns")
    print(f"- {os.cpu_count()} cores, load {load_before[0]:.2f} before and {load_after[0]:.2f} after")
    print(f"- wall time of the whole process, from the spawn to the wait")
    print()
    print("| process | wall median | wall p95 | wall min | wall max | CPU median | CPU p95 | peak RSS |")
    print("|---|---|---|---|---|---|---|---|")
    for side, name, w, c in [("zan", "`lake` proxy of zan", zan_wall, zan_cpu), ("floor", f"`{args.floor}`", floor_wall, floor_cpu)]:
        print(f"| {name} | {ms(w['median'])} | {ms(w['p95'])} | {ms(w['min'])} | {ms(w['max'])} | {ms(c['median'])} | {ms(c['p95'])} | {peak[side] / 1e6:.1f} MB |")
    print()
    print(f"Lake of the toolchain, one run for the reference answer: peak RSS {lake_usage.ru_maxrss * 1024 / 1e6:.0f} MB.")
    print("On Linux a child starts with the peak RSS of this script, so a peak RSS near that of the floor is the script, not the process.")
    for error in errors:
        print(f"::error::{error}")
    return 1 if errors else 0


if __name__ == "__main__":
    sys.exit(main())
