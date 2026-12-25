"""Compare the build files that two ways of getting the Mathlib cache give.

Usage:
  tree.py snap ROOT OUT      write the build files under ROOT now to OUT
  tree.py list ROOT SNAP OUT write path, mode, size and SHA-256 of each build
                             file under ROOT that is not in SNAP to OUT
  tree.py drop ROOT SNAP     remove each build file under ROOT not in SNAP
  tree.py cmp A B            fail if A and B do not have the same files with
                             the same bytes, or have under 1000 files

The build files are the files under .lake/build of ROOT and of each package
in .lake/packages. The JavaScript of ProofWidgets comes from Lake, not from
the cache, so `list` and `drop` skip it. `cmp` shows the modes that differ,
but does not fail for them: Lake does not read the mode.
"""

import hashlib
import os
import stat
import sys


def files(root):
    dirs = [os.path.join(root, ".lake", "build")]
    packages = os.path.join(root, ".lake", "packages")
    if os.path.isdir(packages):
        for name in sorted(os.listdir(packages)):
            dirs.append(os.path.join(packages, name, ".lake", "build"))
    for top in dirs:
        for base, _, names in os.walk(top):
            for name in names:
                path = os.path.join(base, name)
                rel = os.path.relpath(path, root).replace(os.sep, "/")
                yield rel, path


def sha256(path):
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for block in iter(lambda: f.read(1 << 20), b""):
            h.update(block)
    return h.hexdigest()


def digest(path):
    if path.endswith(".hash"):
        with open(path, "rb") as f:
            text = f.read()
        if 0 < len(text) <= 16 and all(c in b"0123456789abcdef" for c in text):
            return f"number:{int(text, 16):016x}"
    return sha256(path)


def new_files(root, snap_file):
    with open(snap_file, encoding="utf-8") as f:
        snap = set(f.read().split("\n"))
    for rel, path in files(root):
        if rel not in snap and "/.lake/build/js/" not in rel:
            yield rel, path


def load(list_file):
    rows = {}
    with open(list_file, encoding="utf-8") as f:
        for line in f:
            rel, mode, size, value = line.rstrip("\n").rsplit(" ", 3)
            rows[rel] = (mode, size, value)
    return rows


def compare(a_file, b_file):
    a, b = load(a_file), load(b_file)
    only_a = sorted(set(a) - set(b))
    only_b = sorted(set(b) - set(a))
    both = sorted(set(a) & set(b))
    bytes_differ = [r for r in both if a[r][2] != b[r][2]]
    modes = {}
    for r in both:
        if a[r][0] != b[r][0]:
            key = f"{a[r][0]} -> {b[r][0]}"
            modes[key] = modes.get(key, 0) + 1
    kinds = {}
    for r in both:
        ext = os.path.splitext(r)[1]
        kinds[ext] = kinds.get(ext, 0) + 1
    print(f"{a_file}: {len(a)} files, {b_file}: {len(b)} files")
    print(f"by extension: {sorted(kinds.items())}")
    print(f"only in A: {len(only_a)}, only in B: {len(only_b)}, bytes differ: {len(bytes_differ)}")
    print(f"modes A -> B: {modes}")
    for name, rows in (("only in A", only_a), ("only in B", only_b), ("bytes", bytes_differ)):
        for r in rows[:20]:
            print(f"{name}: {r} {a.get(r)} {b.get(r)}")
    if len(a) < 1000:
        print("too few files", file=sys.stderr)
        return 1
    if only_a or only_b or bytes_differ:
        print("DIFFERENT", file=sys.stderr)
        return 1
    print("SAME BYTES")
    return 0


def main():
    cmd = sys.argv[1]
    if cmd == "snap":
        with open(sys.argv[3], "w", encoding="utf-8") as out:
            for rel, _ in files(sys.argv[2]):
                out.write(rel + "\n")
        return 0
    if cmd == "list":
        rows = []
        for rel, path in new_files(sys.argv[2], sys.argv[3]):
            st = os.lstat(path)
            rows.append(f"{rel} {stat.S_IMODE(st.st_mode):o} {st.st_size} {digest(path)}")
        with open(sys.argv[4], "w", encoding="utf-8") as out:
            out.write("".join(r + "\n" for r in sorted(rows)))
        print(f"{len(rows)} files")
        return 0
    if cmd == "drop":
        n = 0
        for _, path in new_files(sys.argv[2], sys.argv[3]):
            os.chmod(path, stat.S_IWRITE | stat.S_IREAD)
            os.remove(path)
            n += 1
        print(f"removed {n} files")
        return 0
    if cmd == "cmp":
        return compare(sys.argv[2], sys.argv[3])
    print(__doc__, file=sys.stderr)
    return 2


if __name__ == "__main__":
    sys.exit(main())
