"""Print the number of files and one SHA-256 over the paths, modes and
contents of each file under a directory, in sorted path order.

usage: tree.py DIR
"""

import hashlib
import os
import sys

root = sys.argv[1]
paths = []
for dirpath, _, names in os.walk(root):
    for name in names:
        paths.append(os.path.relpath(os.path.join(dirpath, name), root))
paths.sort()
total = hashlib.sha256()
for path in paths:
    full = os.path.join(root, path)
    mode = os.lstat(full).st_mode & 0o7777
    h = hashlib.sha256()
    with open(full, "rb") as f:
        for block in iter(lambda: f.read(1 << 20), b""):
            h.update(block)
    total.update(f"{mode:o} {path} {h.hexdigest()}\n".encode())
print(len(paths), total.hexdigest()[:16])
