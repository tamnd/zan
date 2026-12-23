"""Temporary: does another process stall while zan clones a tree?

`run OUT SECONDS OTHER TREE`: for SECONDS, loop over four operations and
write one line for each to OUT: the start time, the kind and the time it
took. The kinds: `write` (64 KiB into a new file in OTHER, then fsync),
`meta` (create and delete an empty file in OTHER), `read` (64 KiB of a
file of TREE, a different file each time), `stat` (a file of TREE).

`sum OUT T0 T1 LABEL`: for the operations that started between T0 and T1,
and for the others, print the count, the median and the largest time of
each kind.
"""
import os
import sys
import time


def run(out, seconds, other, tree):
    files = []
    for d, _, names in os.walk(tree):
        files.extend(os.path.join(d, n) for n in names)
        if len(files) > 50000:
            break
    files.sort()
    os.makedirs(other, exist_ok=True)
    data = os.urandom(65536)
    end = time.time() + seconds
    i = 0
    with open(out, "w") as log:
        while time.time() < end:
            i += 1
            for kind in ("write", "meta", "read", "stat"):
                t = time.time()
                m = time.monotonic()
                if kind == "write":
                    p = os.path.join(other, f"w{i % 64}")
                    with open(p, "wb") as f:
                        f.write(data)
                        f.flush()
                        os.fsync(f.fileno())
                elif kind == "meta":
                    p = os.path.join(other, f"m{i}")
                    open(p, "wb").close()
                    os.unlink(p)
                elif kind == "read" and files:
                    with open(files[(i * 7919) % len(files)], "rb") as f:
                        f.read(65536)
                elif kind == "stat" and files:
                    os.stat(files[(i * 104729) % len(files)])
                log.write(f"{t:.6f} {kind} {time.monotonic() - m:.6f}\n")


def summary(out, t0, t1, label):
    inside, outside = {}, {}
    with open(out) as log:
        for line in log:
            t, kind, took = line.split()
            group = inside if t0 <= float(t) <= t1 else outside
            group.setdefault(kind, []).append(float(took))
    for name, group in (("during", inside), ("outside", outside)):
        parts = []
        for kind in ("write", "meta", "read", "stat"):
            xs = sorted(group.get(kind, []))
            if xs:
                parts.append(
                    f"{kind} n={len(xs)} med={xs[len(xs) // 2] * 1000:.2f}ms max={xs[-1] * 1000:.1f}ms"
                )
        print(f"  stall {label} {name}: " + "; ".join(parts))


if sys.argv[1] == "run":
    run(sys.argv[2], float(sys.argv[3]), sys.argv[4], sys.argv[5])
else:
    summary(sys.argv[2], float(sys.argv[3]), float(sys.argv[4]), sys.argv[5])
