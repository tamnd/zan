"""Sum up the runs of `repeat-env` (spec 13, the `lake env` row of 19.3).

Reads the lines `LABEL WALL_NS MAXRSS_KB EXIT` of `repeat-env.c` on stdin,
writes a Markdown table to stdout and the JSON to `--out`. The label `floor`
is the cost to start any process. For each other label the table gives the
median, the 95th percentile and the slowest wall time, the median of the
time over the floor of the same round, and the peak resident set of all
runs. Usage:

    repeat-env ... | repeat-env.py --out FILE [--wall-ms 5] [--rss-mb 15]
"""

import argparse
import json
import math
import sys


def quantile(values, q):
    """The nearest-rank quantile `q` of `values`."""
    ordered = sorted(values)
    return ordered[max(0, math.ceil(q * len(ordered)) - 1)]


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--out", required=True)
    parser.add_argument("--wall-ms", type=float, default=5.0, help="the limit of the time over the floor")
    parser.add_argument("--rss-mb", type=float, default=15.0, help="the limit of the peak resident set")
    args = parser.parse_args()

    walls = {}
    peaks = {}
    exits = {}
    for line in sys.stdin:
        label, wall_ns, rss_kb, code = line.split("\t")
        walls.setdefault(label, []).append(int(wall_ns) / 1e6)
        peaks[label] = max(peaks.get(label, 0), int(rss_kb))
        if int(code) != 0:
            exits[label] = exits.get(label, 0) + 1
    if "floor" not in walls:
        sys.exit("repeat-env.py: no floor runs")

    floor = walls["floor"]
    result = {}
    for label in sorted(walls, key=lambda name: name != "floor"):
        values = walls[label]
        over = [v - f for v, f in zip(values, floor)]
        result[label] = {
            "runs": len(values),
            "median_ms": quantile(values, 0.5),
            "p95_ms": quantile(values, 0.95),
            "max_ms": max(values),
            "min_ms": min(values),
            "over_floor_median_ms": quantile(over, 0.5),
            "over_floor_p95_ms": quantile(over, 0.95),
            "max_rss_bytes": peaks[label] * 1024,
            "failed_runs": exits.get(label, 0),
        }
    with open(args.out, "w", encoding="utf-8") as out:
        json.dump(result, out, indent=2)

    print("| Command | Runs | Median ms | p95 ms | Slowest ms | Median over `true` ms | Peak RSS MB | Failed |")
    print("|---|---|---|---|---|---|---|---|")
    for label, r in result.items():
        print(
            f"| {label} | {r['runs']} | {r['median_ms']:.2f} | {r['p95_ms']:.2f} | {r['max_ms']:.2f} "
            f"| {r['over_floor_median_ms']:.2f} | {r['max_rss_bytes'] / 2**20:.1f} | {r['failed_runs']} |"
        )
    print()
    for label, r in result.items():
        if label == "floor" or label == "lake":
            continue
        wall_ok = r["over_floor_median_ms"] < args.wall_ms
        rss_ok = r["max_rss_bytes"] < args.rss_mb * 2**20
        print(
            f"- {label}: median over `true` {r['over_floor_median_ms']:.2f} ms "
            f"({'less than' if wall_ok else 'not less than'} {args.wall_ms:g} ms), peak RSS "
            f"{r['max_rss_bytes'] / 2**20:.1f} MB ({'less than' if rss_ok else 'not less than'} {args.rss_mb:g} MB)"
        )
    if exits:
        sys.exit(f"repeat-env.py: failed runs: {exits}")


if __name__ == "__main__":
    main()
