"""Temporary: list the files of the Mathlib build trees of a project.

Arguments: root full|stat. Each line has the path, the inode, the mtime
in nanoseconds, the size, the mode and the link count. With `full` it
has the SHA-256 of the bytes too.
"""
import concurrent.futures
import glob
import hashlib
import os
import sys

root, kind = sys.argv[1], sys.argv[2]
paths = []
for tree in sorted(glob.glob(os.path.join(root, ".lake/packages/*/.lake/build"))):
    for d, dirs, files in os.walk(tree):
        dirs.sort()
        paths.append(d)
        paths.extend(os.path.join(d, f) for f in sorted(files))


def sha(path):
    if not os.path.isfile(path) or os.path.islink(path):
        return "-"
    h = hashlib.sha256()
    with open(path, "rb") as f:
        while chunk := f.read(1 << 20):
            h.update(chunk)
    return h.hexdigest()


with concurrent.futures.ThreadPoolExecutor(8) as pool:
    sums = pool.map(sha, paths) if kind == "full" else ("-" for _ in paths)
    for path, digest in zip(paths, sums):
        st = os.lstat(path)
        rel = os.path.relpath(path, root)
        print(rel, st.st_ino, st.st_mtime_ns, st.st_size, oct(st.st_mode), st.st_nlink, digest)
