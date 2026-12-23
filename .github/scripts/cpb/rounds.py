"""Temporary: sum up the rounds of cpb.sh.

Argument: the file with one line per run, as `timed` prints it:
`FS cores=C rN METHOD wall=...s rss=...MiB cpu=...s exit=E disk=...MiB`.
For each core count, print the median, smallest and largest wall time,
CPU time and disk of each method, and the cost of A and B1 against U in
the same round (alternating pairs), in seconds and percent.
"""
import re
import statistics
import sys

runs = {}
pat = re.compile(
    r"cores=(\S+) r(\d+) (\S+) wall=([\d.]+)s rss=\d+MiB cpu=([\d.]+)s exit=(\d+) disk=(-?\d+)MiB"
)
with open(sys.argv[1]) as f:
    for line in f:
        m = pat.search(line)
        if m:
            cores, r, method, wall, cpu, code, disk = m.groups()
            runs[(cores, int(r), method)] = (float(wall), float(cpu), int(code), int(disk))


def spread(xs, unit):
    return f"med={statistics.median(xs):.1f}{unit} min={min(xs):.1f} max={max(xs):.1f}"


for cores in sorted({k[0] for k in runs}):
    print(f"cores={cores}")
    for method in ("U", "A", "B1", "Ax", "B2"):
        rows = [v for k, v in runs.items() if k[0] == cores and k[2] == method]
        if not rows:
            continue
        bad = sum(1 for v in rows if v[2] != 0)
        print(
            f"  {method:3} n={len(rows)} wall {spread([v[0] for v in rows], 's')}"
            f"  cpu {spread([v[1] for v in rows], 's')}"
            f"  disk {spread([v[3] for v in rows], 'MiB')}" + (f"  FAILED={bad}" if bad else "")
        )
    for method in ("A", "B1"):
        dt, dp, dc, dd = [], [], [], []
        for (c, r, m), v in runs.items():
            u = runs.get((c, r, "U"))
            if c == cores and m == method and u:
                dt.append(v[0] - u[0])
                dp.append(100 * (v[0] - u[0]) / u[0])
                dc.append(v[1] - u[1])
                dd.append(100 * (v[3] - u[3]) / u[3] if u[3] else 0.0)
        if dt:
            print(
                f"  {method} - U in the same round: time {spread(dt, 's')} ({spread(dp, '%')})"
                f"  cpu {spread(dc, 's')}  disk {spread(dd, '%')}"
            )
