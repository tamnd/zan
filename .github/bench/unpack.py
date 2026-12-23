"""Unpack a list of .ltar files the way `zan cache get` runs leantar.

usage: unpack.py LEANTAR LIST OUT PROCESSES

PROCESSES threads take up to 256 files at a time from one queue and give
each batch to one `leantar -x --delete-corrupted -j -` process, with the
JSON list of files on standard input and RAYON_NUM_THREADS=2, in OUT.

It prints one line: wall seconds, user seconds, sys seconds and the peak
memory of one leantar process in KiB. It exits 1 if a leantar process
fails.
"""

import json
import os
import resource
import subprocess
import sys
import threading
import time

MAX_BATCH = 256

leantar, list_path, out, processes = sys.argv[1], sys.argv[2], sys.argv[3], int(sys.argv[4])
with open(list_path) as f:
    files = [line.strip() for line in f if line.strip()]

lock = threading.Lock()
failed = []
env = dict(os.environ, RAYON_NUM_THREADS="2")


def worker():
    while True:
        with lock:
            if not files:
                return
            batch = files[:MAX_BATCH]
            del files[:MAX_BATCH]
        result = subprocess.run(
            [leantar, "-x", "--delete-corrupted", "-j", "-"],
            input=json.dumps(batch).encode(),
            cwd=out,
            env=env,
            stdout=subprocess.DEVNULL,
        )
        if result.returncode != 0:
            with lock:
                failed.append(result.returncode)


before = resource.getrusage(resource.RUSAGE_CHILDREN)
start = time.monotonic()
threads = [threading.Thread(target=worker) for _ in range(processes)]
for thread in threads:
    thread.start()
for thread in threads:
    thread.join()
wall = time.monotonic() - start
after = resource.getrusage(resource.RUSAGE_CHILDREN)
user = after.ru_utime - before.ru_utime
sys_time = after.ru_stime - before.ru_stime
print(f"{wall:.2f} {user:.2f} {sys_time:.2f} {after.ru_maxrss}")
sys.exit(1 if failed else 0)
