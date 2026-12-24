"""Temporary (clone-tree2 bench): list the files of the Mathlib build trees under a root.

Arguments: root full|content. The trees are `.lake/packages/*/.lake/build`
of the root (a project or a tree of the store). With `content`, each line
has the path, the size, the mode bits and the SHA-256 of a file. With
`full`, it also has the inode and the mtime in nanoseconds.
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
        paths.extend(os.path.join(d, f) for f in sorted(files))


def sha(path):
    h = hashlib.sha256()
    with open(path, "rb") as f:
        while chunk := f.read(1 << 20):
            h.update(chunk)
    return h.hexdigest()


with concurrent.futures.ThreadPoolExecutor(8) as pool:
    for path, digest in zip(paths, pool.map(sha, paths)):
        st = os.lstat(path)
        rel = os.path.relpath(path, root)
        line = f"{rel} {st.st_size} {oct(st.st_mode & 0o777)} {digest}"
        if kind == "full":
            line += f" {st.st_ino} {st.st_mtime_ns}"
        print(line)
