"""Temporary (clone-tree2 bench): sum up the rounds of ctb.sh.

Argument: the file with one line per run, as `timed` prints it:
`FS cache=K cores=C rN METHOD wall=...s rss=...MiB cpu=...s exit=E disk=...MiB`.
For each cache state and core count, print the median, smallest and
largest wall time and disk of each method, each method against U in the
same round, and the rule of the coordinator:
P1 at most +10% time and disk, P2 at most +3% time (median) and at most
10% of the disk of U, P3 at most a quarter of the time of U.
"""
import re
import statistics
import sys

runs = {}
pat = re.compile(
    r"cache=(\S+) cores=(\S+) r(\d+) (\S+) wall=([\d.]+)s rss=\d+MiB cpu=([\d.]+)s"
    r" exit=(\d+) disk=(-?\d+)MiB"
)
with open(sys.argv[1]) as f:
    for line in f:
        m = pat.search(line)
        if m:
            cache, cores, r, method, wall, cpu, code, disk = m.groups()
            runs[(cache, cores, int(r), method)] = (float(wall), float(cpu), int(code), int(disk))


def spread(xs, unit):
    return f"med={statistics.median(xs):.1f}{unit} min={min(xs):.1f} max={max(xs):.1f}"


for cache, cores in sorted({(k[0], k[1]) for k in runs}):
    print(f"cache={cache} cores={cores}")
    med = {}
    for method in ("U", "P1", "P2", "P3"):
        rows = [v for k, v in runs.items() if k[:2] == (cache, cores) and k[3] == method]
        if not rows:
            continue
        bad = sum(1 for v in rows if v[2] != 0)
        med[method] = (
            statistics.median(v[0] for v in rows),
            statistics.median(v[3] for v in rows),
        )
        print(
            f"  {method:3} n={len(rows)} wall {spread([v[0] for v in rows], 's')}"
            f"  cpu {spread([v[1] for v in rows], 's')}"
            f"  disk {spread([v[3] for v in rows], 'MiB')}" + (f"  FAILED={bad}" if bad else "")
        )
    pct = {}
    for method in ("P1", "P2", "P3"):
        dp, dd = [], []
        for (k, c, r, m), v in runs.items():
            u = runs.get((k, c, r, "U"))
            if (k, c) == (cache, cores) and m == method and u:
                dp.append(100 * v[0] / u[0])
                dd.append(100 * v[3] / u[3] if u[3] else 0.0)
        if dp:
            pct[method] = (statistics.median(dp), statistics.median(dd))
            print(
                f"  {method} / U in the same round: time {spread(dp, '%')}  disk {spread(dd, '%')}"
            )
    if "U" in med and all(m in pct for m in ("P1", "P2", "P3")):
        checks = [
            ("P1 time <= 110% of U", pct["P1"][0] <= 110),
            ("P1 disk <= 110% of U", pct["P1"][1] <= 110),
            ("P2 time <= 103% of U", pct["P2"][0] <= 103),
            ("P2 disk <= 10% of U", pct["P2"][1] <= 10),
            ("P3 time <= 25% of U", pct["P3"][0] <= 25),
        ]
        for text, ok in checks:
            print(f"  rule: {text}: {'yes' if ok else 'NO'}")
        print(f"  gate: P2 time <= 110% of U: {'yes' if pct['P2'][0] <= 110 else 'NO, STOP'}")
