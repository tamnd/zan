"""Watch the writes to the disks until SIGTERM, then print one line.

usage: iowatch.py LOG

Each second it writes to LOG: the seconds since the start, the MB written
to the disks, Dirty and Writeback in MB, and the seconds that some and all
tasks waited for I/O (from /proc/pressure/io).

At the end it prints: seconds, MB written, peak Dirty MB, peak Writeback
MB, some-wait seconds and full-wait seconds.
"""

import re
import signal
import sys
import time

DISK = re.compile(r"^(sd[a-z]+|vd[a-z]+|xvd[a-z]+|nvme\d+n\d+)$")


def written():
    total = 0
    with open("/proc/diskstats") as f:
        for line in f:
            parts = line.split()
            if DISK.match(parts[2]):
                total += int(parts[9]) * 512
    return total / 1e6


def meminfo():
    values = {}
    with open("/proc/meminfo") as f:
        for line in f:
            key, rest = line.split(":", 1)
            if key in ("Dirty", "Writeback"):
                values[key] = int(rest.split()[0]) / 1024
    return values["Dirty"], values["Writeback"]


def pressure():
    out = {}
    with open("/proc/pressure/io") as f:
        for line in f:
            kind, *fields = line.split()
            out[kind] = int(dict(x.split("=") for x in fields)["total"]) / 1e6
    return out.get("some", 0.0), out.get("full", 0.0)


stop = False


def handler(*_):
    global stop
    stop = True


signal.signal(signal.SIGTERM, handler)
start = time.monotonic()
w0 = written()
some0, full0 = pressure()
peak_dirty = peak_wb = 0.0
with open(sys.argv[1], "w") as log:
    while True:
        dirty, wb = meminfo()
        peak_dirty, peak_wb = max(peak_dirty, dirty), max(peak_wb, wb)
        some, full = pressure()
        t = time.monotonic() - start
        log.write(f"{t:.1f} {written() - w0:.0f} {dirty:.0f} {wb:.0f} {some - some0:.2f} {full - full0:.2f}\n")
        log.flush()
        if stop:
            break
        time.sleep(1)
some, full = pressure()
print(f"{time.monotonic() - start:.1f} {written() - w0:.0f} {peak_dirty:.0f} {peak_wb:.0f} {some - some0:.2f} {full - full0:.2f}")
