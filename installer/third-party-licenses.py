#!/usr/bin/env python3
"""Write the licenses of the crates that are part of the zan program.

    python3 installer/third-party-licenses.py THIRD_PARTY_LICENSES.txt

The licenses of the crates ask for a copy of their text next to the program.
The file lists each crate that zan links on one of the release targets, with
its version, its license and its source. The text of the license files comes
after the list. Equal texts are in the file one time.

The script fails when a crate has no license file.
"""

import json
import re
import subprocess
import sys
from pathlib import Path

TARGETS = [
    "x86_64-unknown-linux-gnu",
    "aarch64-unknown-linux-gnu",
    "x86_64-unknown-linux-musl",
    "aarch64-unknown-linux-musl",
    "aarch64-apple-darwin",
    "x86_64-apple-darwin",
    "x86_64-pc-windows-msvc",
]

FILE_NAME = re.compile(r"^(licen[cs]e|copying|copyright|notice|unlicense|mpl-)", re.I)

# Directories of a crate whose files are not part of the program.
SKIP = {"tests", "test", "benches", "examples", "fuzz", "target", ".git"}

# The C library zstd lets you choose between BSD and GPL-2.0. zan uses it with
# the BSD license, so the GPL text does not apply to the program.
NOT_CHOSEN = {("zstd-sys", "zstd/COPYING")}

# The license that zan uses for a crate that lets you choose, when the other
# choice has more conditions for the program.
CHOSEN = {
    "priority-queue": "MPL-2.0",
    # The text of MIT is in KEPT.
    "objc2-core-foundation": "MIT",
    "objc2-core-services": "MIT",
}

# Crates whose package has no license file. The file here is the one in the
# repository of the crate.
KEPT = {
    "objc2-core-foundation": "installer/licenses/objc2-LICENSE-MIT.txt",
    "objc2-core-services": "installer/licenses/objc2-LICENSE-MIT.txt",
}


def metadata(target):
    command = ["cargo", "metadata", "--locked", "--format-version", "1"]
    command += ["--filter-platform", target]
    return json.loads(subprocess.run(command, check=True, stdout=subprocess.PIPE).stdout)


def closure(data):
    """The packages that the program `zan` links, by their id, and the ids of
    the packages that each one needs. `sbom.py` uses this function too."""
    packages = {package["id"]: package for package in data["packages"]}
    nodes = {node["id"]: node for node in data["resolve"]["nodes"]}
    root = next(p["id"] for p in packages.values() if p["name"] == "zan" and p["source"] is None)
    seen = {}
    todo = [root]
    while todo:
        package = todo.pop()
        if package in seen:
            continue
        needs = seen[package] = []
        for dep in nodes[package]["deps"]:
            # A kind of null is a normal dependency. The others are for
            # tests and for build scripts.
            if any(kind["kind"] is None for kind in dep["dep_kinds"]):
                target = packages[dep["pkg"]]["targets"]
                if not any("proc-macro" in t["kind"] for t in target):
                    needs.append(dep["pkg"])
        todo += needs
    return {i: packages[i] for i in seen}, seen


def linked(data):
    """The packages of other people that the program `zan` links."""
    packages, _ = closure(data)
    return {i: package for i, package in packages.items() if package["source"] is not None}


def license_files(directory):
    """The license files of a crate, also those of C code inside it."""
    found = []
    for path in sorted(directory.iterdir()):
        if path.is_dir():
            if path.name not in SKIP:
                found += license_files(path)
        elif FILE_NAME.match(path.name) and path.suffix not in {".rs", ".py", ".toml", ".json"}:
            found.append(path)
    return found


def main():
    if len(sys.argv) != 2:
        sys.exit(__doc__)
    packages = {}
    for target in TARGETS:
        packages.update(linked(metadata(target)))

    lines = []
    texts = {}
    missing = []
    for package in sorted(packages.values(), key=lambda p: (p["name"], p["version"])):
        name = f"{package['name']} {package['version']}"
        source = package["repository"] or f"https://crates.io/crates/{package['name']}"
        license = package["license"] or "see the text below"
        lines.append(f"{name}\n    License: {license}\n    Source: {source}")
        if package["name"] in CHOSEN:
            lines.append(f"    zan uses {name} under {CHOSEN[package['name']]}.")
        root = Path(package["manifest_path"]).parent
        files = [
            path
            for path in license_files(root)
            if (package["name"], path.relative_to(root).as_posix()) not in NOT_CHOSEN
        ]
        labels = [path.relative_to(root).as_posix() for path in files]
        if not files and package["name"] in KEPT:
            files = [Path(__file__).parent.parent / KEPT[package["name"]]]
            labels = [f"{Path(KEPT[package['name']]).name} of {source}"]
        if not files:
            missing.append(f"{name} ({license}, {source})")
        for path, label in zip(files, labels):
            text = path.read_text(encoding="utf-8", errors="replace")
            text = "\n".join(line.rstrip() for line in text.splitlines()).strip("\n")
            texts.setdefault(text, []).append(f"{name}: {label}")
    if missing:
        sys.exit("No license file in these crates:\n  " + "\n  ".join(missing))

    rule = "=" * 78
    out = [
        "The zan program contains the crates below. Each one has its own license.\n"
        "The license of zan itself is in the file LICENSE.",
        "\n".join(lines),
    ]
    for text, users in texts.items():
        out.append(f"{rule}\n" + "\n".join(users) + f"\n{rule}\n\n{text}")
    Path(sys.argv[1]).write_text("\n\n".join(out) + "\n", encoding="utf-8")
    print(f"{sys.argv[1]}: {len(packages)} crates, {len(texts)} texts")


if __name__ == "__main__":
    main()
