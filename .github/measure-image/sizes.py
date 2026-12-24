"""Print the size of each class of files, unpacked and as `tar | zstd`.

Usage: python3 -I sizes.py KIND ROOT   (KIND: toolchain or packages)
"""

import collections
import os
import pathlib
import subprocess
import sys

KIND, ROOT = sys.argv[1], pathlib.Path(sys.argv[2])
SUFFIXES = [
    ".olean.server", ".olean.private", ".olean", ".ilean", ".ir.sig", ".ir",
    ".hash", ".trace", ".ltar", ".bc", ".c", ".a", ".so", ".lean", ".h",
]


def kind_of(rel):
    parts = rel.parts
    if KIND == "packages" and ".git" in parts:
        return ".git"
    if KIND == "toolchain" and parts[0] in ("bin", "share", "include", "src"):
        return parts[0] + "/"
    name = rel.name
    for suffix in SUFFIXES:
        if name.endswith(suffix):
            return suffix
    if ".so." in name:
        return ".so"
    return "other"


def main():
    files = collections.defaultdict(list)
    size = collections.Counter()
    disk = collections.Counter()
    for base, _, names in os.walk(ROOT):
        for name in names:
            path = pathlib.Path(base, name)
            rel = path.relative_to(ROOT)
            stat = path.lstat()
            files[kind_of(rel)].append(str(rel))
            size[kind_of(rel)] += stat.st_size
            disk[kind_of(rel)] += stat.st_blocks * 512
    print(f"| {KIND} | files | MB | MB on disk | zstd -3 MB | gzip -6 MB |")
    print("|---|---:|---:|---:|---:|---:|")
    classes = sorted(files, key=lambda c: -size[c])
    for name in [*classes, "ALL"]:
        chosen = files[name] if name != "ALL" else sorted(sum(files.values(), []))
        data = "\0".join(sorted(chosen)).encode()
        out = []
        for tool in ("zstd -3 -T0 -q", "pigz -6"):
            if name in (".hash", ".trace", "other") and tool.startswith("pigz"):
                out.append("")
                continue
            run = subprocess.run(
                f"tar -C '{ROOT}' --null -T - -cf - | {tool} | wc -c",
                shell=True, input=data, stdout=subprocess.PIPE, check=True)
            out.append(f"{int(run.stdout) / 1e6:.1f}")
        total = sum(size.values()) if name == "ALL" else size[name]
        blocks = sum(disk.values()) if name == "ALL" else disk[name]
        print(f"| {name} | {len(chosen)} | {total / 1e6:.1f} | {blocks / 1e6:.1f} | {out[0]} | {out[1]} |", flush=True)


main()
