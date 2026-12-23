"""Temporary: run one command, print its wall time and peak RSS.

Arguments: label stdout-file cwd command... The output of the command
goes to stdout-file. One child per process, so RUSAGE_CHILDREN is the
child.
"""
import resource
import subprocess
import sys
import time

label, out, cwd = sys.argv[1], sys.argv[2], sys.argv[3]
cmd = sys.argv[4:]
with open(out, "wb") as f:
    t = time.monotonic()
    code = subprocess.call(cmd, stdout=f, stderr=subprocess.STDOUT, cwd=cwd)
    wall = time.monotonic() - t
rss = resource.getrusage(resource.RUSAGE_CHILDREN).ru_maxrss
if sys.platform != "darwin":
    rss *= 1024
print(f"{label} wall={wall:.3f}s rss={rss >> 20}MiB exit={code}", flush=True)
