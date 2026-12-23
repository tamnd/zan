"""Print the number of files and one SHA-256 over the paths, modes and
contents of each file under a directory, in sorted path order.

usage: tree.py DIR
       tree.py --packages PROJECT

With --packages, the files are those of `.lake/build` in PROJECT and in
each package of PROJECT. The files of the Mathlib package get the path
`.lake/build/...`, because zan gives leantar the Mathlib directory as the
base for them. The files of the other packages keep the path
`.lake/packages/NAME/.lake/build/...`, as in the `.ltar` files. This is the
tree that one leantar run gives in an empty directory for the whole list
of `.ltar` files, so the two hashes can be compared. A path that two
packages have is an error.

If TREE_LIST is set, the "mode path sha256" line of each file goes to the
file that it names.
"""

import hashlib
import os
import sys


def walk(root, prefix, files):
    for dirpath, _, names in os.walk(root):
        for name in names:
            full = os.path.join(dirpath, name)
            path = os.path.join(prefix, os.path.relpath(full, root))
            if path in files:
                sys.exit(f"two packages have {path}")
            files[path] = full


files = {}
if sys.argv[1] == "--packages":
    project = sys.argv[2]
    packages = os.path.join(project, ".lake", "packages")
    build = os.path.join(".lake", "build")
    roots = [(os.path.join(project, build), build)]
    if os.path.isdir(packages):
        for p in sorted(os.listdir(packages)):
            prefix = build if p == "mathlib" else os.path.join(".lake", "packages", p, build)
            roots.append((os.path.join(packages, p, build), prefix))
    for root, prefix in roots:
        if os.path.isdir(root):
            walk(root, prefix, files)
else:
    walk(sys.argv[1], "", files)

total = hashlib.sha256()
lines = open(os.environ["TREE_LIST"], "w") if os.environ.get("TREE_LIST") else None
for path in sorted(files):
    full = files[path]
    mode = os.lstat(full).st_mode & 0o7777
    h = hashlib.sha256()
    with open(full, "rb") as f:
        for block in iter(lambda: f.read(1 << 20), b""):
            h.update(block)
    line = f"{mode:o} {path} {h.hexdigest()}\n"
    total.update(line.encode())
    if lines:
        lines.write(line)
print(len(files), total.hexdigest()[:16])
