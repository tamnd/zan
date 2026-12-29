"""Check what a new Mathlib project costs, and which files it gets.

Usage: python3 -I check.py disk ZAN OLD DISK OUT
       python3 -I check.py files ZAN TAG WORK OUT

`disk` checks exit criteria 2.5 and 2.8. DISK is an empty directory at the top
of its own file system, XFS or btrfs. The home directory, the store and the
projects are all on it, so the used space of the file system is what they
need together:

1. One project for each of two Mathlib versions, then three more. The five
   projects may use at most 1.2 times the space of the first two.
2. More projects, each with the files of the store in memory. One more project
   must need less than 200 MB. The median counts, because on btrfs about one
   project in ten takes 30 MiB more than the others, with the same files.
3. Lake must find Mathlib up to date in the last project.

The criterion also says that the build files are there in less than 5 s. But
the runners are too different for that: the same zan needed 3.1 s on XFS on
one runner, and more than 8 s on another. So the projects of step 2 are made
in turns by ZAN and by OLD, a zan 0.1.0, which met the criterion. The median
of ZAN may be at most 1.2 times the one of OLD. The time is the one that zan
prints. The page of the run says if it is below 5 s on this runner.

`files` checks exit criterion 1.3. It makes one project with a manifest, and a
copy of it. `lake exe cache get` fills the one and `zan cache get` the other.
Each file, link and directory must be the same, apart from:

- Git's own data and Lake's compiled configuration,
- the build of the program `cache`, which zan does not need,
- `Batteries.Tactic.OpenPrivate`, which Lake compiles for that program,
- the records of zan in `.lake/zan`, and an empty `.lake` in a package without
  build files, which zan makes before it writes these records.

Then Lake must find Mathlib up to date in the project of zan.

Both write OUT/result.json and exit with 1 if there is a fault.
"""

import argparse
import hashlib
import json
import os
import pathlib
import re
import shutil
import statistics
import subprocess
import sys
import time
from concurrent.futures import ThreadPoolExecutor

MIB = 1024 * 1024
FIRST, SECOND = "v4.37.1", "v4.36.0"
WARM = 5
# The limits of the criteria. 200 MB are 190 MiB.
RATIO, SECONDS, NEW_MIB = 1.2, 5.0, 190
# How much slower than the old zan is still the same.
SLOWER = 1.2
GOT = re.compile(r"Got the Mathlib cache for ([\d,]+) modules in (?:(\d+)m )?([\d.]+)(ms|s)\b")
TRIES = 3
SHOWN = 40

SKIPPED = re.compile(r"(^|/)\.git$|(^|/)\.lake/config$")
ZAN_ONLY = re.compile(r"^\.lake/zan(/|$)")
CACHE_PROGRAM = re.compile(
    r"^\.lake/packages/mathlib/\.lake/build/(bin(/|$)|(lib/lean|ir)/Cache([./]|$))"
)
PACKAGE_LAKE = re.compile(r"^\.lake/packages/[^/]+/\.lake$")
OPEN_PRIVATE = re.compile(
    r"^\.lake/packages/batteries/\.lake/build/(lib/lean|ir)/Batteries/Tactic/OpenPrivate\."
)


class Failure(Exception):
    """The check cannot go on."""


def run(args, cwd=None, env=None, tries=1):
    """Run a program, and give its output. Try again if it can be the network."""
    for left in reversed(range(tries)):
        done = subprocess.run(
            [str(a) for a in args], cwd=cwd, env=env, text=True, errors="replace",
            stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, check=False,
        )
        if done.returncode == 0:
            return done.stdout
        print(done.stdout[-4000:], flush=True)
        if left:
            time.sleep(20)
    raise Failure(f"`{' '.join(str(a) for a in args)}` failed with {done.returncode}")


def real_lake(zan, root, env=None):
    """The `lake` of the toolchain, not the proxy of zan."""
    text = run([zan, "toolchain", "which", "lake"], root, env)
    return next(line for line in text.splitlines() if line.endswith("/bin/lake"))


def up_to_date(zan, root, env):
    """Lake itself must have nothing to build for Mathlib."""
    lake = real_lake(zan, root, env)
    text = run([lake, "build", "--no-build", "Mathlib"], root, env)
    print(text[-600:], flush=True)


# 2.5 and 2.8


def disk(args, result):
    zan, old, top = (pathlib.Path(x).resolve() for x in (args.zan, args.old, args.disk))
    if not os.path.ismount(top):
        raise Failure(f"{top} is not a file system of its own")
    store = top / "store"
    env = {
        **os.environ, "HOME": str(top / "home"), "ZAN_CACHE_DIR": str(store),
        "ZAN_DATA_DIR": str(top / "data"),
    }
    (top / "home").mkdir()

    def used():
        for _ in range(2):
            os.sync()
            time.sleep(3)
        stat = os.statvfs(top)
        return (stat.f_blocks - stat.f_bfree) * stat.f_frsize / MIB

    def project(name, tag, warm=False, program=zan):
        if warm:
            read_all(store)
        before = used()
        text = run([program, "new", name, f"--mathlib={tag}"], top, env)
        found = GOT.search(text)
        if not found or "does not have" in text:
            raise Failure(f"zan did not get all files for {name}:\n{text[-2000:]}")
        seconds = float(found[3]) / (1000 if found[4] == "ms" else 1) + 60 * int(found[2] or 0)
        row = {
            "project": name, "mathlib": tag, "warm": warm, "old": program == old, "seconds": seconds,
            "MiB": round(used() - before),
        }
        print(json.dumps(row), flush=True)
        result["projects"].append(row)
        return row

    result["projects"] = []
    empty = used()
    project("a1", FIRST)
    project("b1", SECOND)
    two = used() - empty
    project("a2", FIRST)
    project("b2", SECOND)
    project("a3", FIRST)
    five = used() - empty
    result.update(two=round(two), five=round(five), ratio=round(five / two, 3))
    if five > two * RATIO:
        result["faults"].append(f"2.8: five projects use {five / two:.3f} times the space of two")

    rows, olds = [], []
    for n in range(1, WARM + 1):
        olds.append(project(f"old{n}", FIRST, warm=True, program=old))
        rows.append(project(f"w{n}", FIRST, warm=True))
    result["seconds"] = statistics.median(row["seconds"] for row in rows)
    result["old seconds"] = statistics.median(row["seconds"] for row in olds)
    result["MiB"] = statistics.median(row["MiB"] for row in rows)
    if result["seconds"] > result["old seconds"] * SLOWER:
        result["faults"].append(
            f"2.5: the build files take {result['seconds']} s, and {result['old seconds']} s with zan 0.1.0"
        )
    if result["MiB"] >= NEW_MIB:
        result["faults"].append(f"2.5: one more project needs {result['MiB']} MiB")
    up_to_date(zan, top / f"w{WARM}", env)


def read_all(root):
    """Bring all files into memory."""

    def read(file):
        with open(file, "rb", buffering=0) as data:
            while data.read(MIB):
                pass

    files = [os.path.join(folder, f) for folder, _, names in os.walk(root) for f in names]
    with ThreadPoolExecutor(8) as pool:
        list(pool.map(read, (f for f in files if os.path.isfile(f))))


# 1.3


def files(args, result):
    zan, work = pathlib.Path(args.zan).resolve(), pathlib.Path(args.work).resolve()
    ours, lakes = work / "zan", work / "lake"
    ours.mkdir(parents=True)
    (ours / "lean-toolchain").write_text(f"leanprover/lean4:{args.tag}\n")
    (ours / "lakefile.toml").write_text(
        'name = "demo"\ndefaultTargets = ["Demo"]\n\n[[require]]\nname = "mathlib"\n'
        f'git = "https://github.com/leanprover-community/mathlib4"\nrev = "{args.tag}"\n\n'
        '[[lean_lib]]\nname = "Demo"\n'
    )
    (ours / "Demo.lean").write_text("import Mathlib\n")
    run([zan, "lock"], ours, tries=TRIES)
    lakes.mkdir()
    for name in ("lean-toolchain", "lakefile.toml", "Demo.lean", "lake-manifest.json"):
        shutil.copyfile(ours / name, lakes / name)

    lake = real_lake(zan, ours)
    # Lake finds `lean` and `leantar` in its toolchain, and nothing of zan.
    env = {k: v for k, v in os.environ.items() if not k.startswith(("ZAN_", "ELAN_", "LAKE_", "LEAN_"))}
    env["PATH"] = os.pathsep.join([str(pathlib.Path(lake).parent), env["PATH"]])
    env["MATHLIB_CACHE_DIR"] = str(work / "lake-cache")
    run([lake, "exe", "cache", "get"], lakes, env, tries=TRIES)
    run([zan, "sync"], ours, tries=TRIES)
    text = run([zan, "cache", "get"], ours, tries=TRIES)
    if "does not have" in text:
        raise Failure(f"the cache of Mathlib {args.tag} is not complete:\n{text[-2000:]}")

    with ThreadPoolExecutor(8) as pool:
        one, two = entries(lakes, pool), entries(ours, pool)
    result.update(lake=len(one), zan=len(two), known={}, unknown=[])
    for file in sorted(one.keys() | two.keys()):
        if one.get(file) == two.get(file):
            continue
        side = "different" if file in one and file in two else "only Lake" if file in one else "only zan"
        reason = known(file, side)
        if side == "only zan" and PACKAGE_LAKE.search(file) and not any((ours / file).iterdir()):
            reason = "empty `.lake` of a package"
        if reason:
            key = f"{side}: {reason}"
            result["known"][key] = result["known"].get(key, 0) + 1
        else:
            result["unknown"].append(f"{side}: {file}")
    if len(one) < 100_000:
        result["faults"].append(f"1.3: Lake got only {len(one)} files, this is not a full Mathlib")
    if result["unknown"]:
        result["faults"].append(f"1.3: {len(result['unknown'])} files are not the same")
        print("\n".join(result["unknown"][:SHOWN]), flush=True)
    up_to_date(zan, ours, env)


def known(file, side):
    """Why a file may differ, or None."""
    if side == "only zan" and ZAN_ONLY.search(file):
        return "records of zan"
    if side == "only Lake" and CACHE_PROGRAM.search(file):
        return "the program `cache`"
    if OPEN_PRIVATE.search(file) and (side != "different" or file.endswith(".trace")):
        return "`OpenPrivate`"
    return None


def entries(root, pool):
    """Each entry below `root`: its type, and the digest of a file."""
    found, regular = {}, []
    todo = [""]
    while todo:
        folder = todo.pop()
        for entry in os.scandir(root / folder):
            name = f"{folder}/{entry.name}".lstrip("/")
            if SKIPPED.search(name):
                continue
            if entry.is_symlink():
                found[name] = ("link", os.readlink(entry.path))
            elif entry.is_dir():
                found[name] = ("directory",)
                todo.append(name)
            else:
                regular.append(name)
    for name, digest in zip(regular, pool.map(lambda n: sha256(root / n), regular), strict=True):
        found[name] = ("file", digest)
    return found


def sha256(file):
    with open(file, "rb") as data:
        return hashlib.file_digest(data, "sha256").hexdigest()


def summary(result):
    """The lines for the page of the run."""
    if result["check"] == "disk":
        lines = [f"### A new Mathlib project on {result['name']}", "", "| Project | Mathlib | Build files | New disk |",
                 "|---|---|---|---|"]
        for row in result.get("projects", []):
            store = (", store in memory" if row["warm"] else "") + (", zan 0.1.0" if row["old"] else "")
            lines.append(f"| {row['project']}{store} | {row['mathlib']} | {row['seconds']} s | {row['MiB']:,} MiB |")
        if "ratio" in result:
            two, five = result["two"], result["five"]
            lines += ["", f"Two projects: {two:,} MiB. Five projects: {five:,} MiB, {result['ratio']} times as much."]
        if "seconds" in result:
            new, before = result["seconds"], result["old seconds"]
            limit = "below" if new < SECONDS else "NOT below"
            lines += ["", f"Build files with the store in memory: {new} s, and {before} s with zan 0.1.0 (medians). "
                      f"On this runner that is {limit} the {SECONDS:.0f} s of criterion 2.5."]
    else:
        lines = [f"### `zan cache get` and `lake exe cache get`, Mathlib {result['name']}", ""]
        if "lake" in result:
            lines.append(f"{result['lake']:,} entries from Lake, {result['zan']:,} from zan.")
            lines += ["", *(f"- {n:,} {key}" for key, n in result["known"].items())]
            lines += [f"- NOT KNOWN {x}" for x in result["unknown"][:SHOWN]]
    lines += ["", *([f"- FAULT {x}" for x in result["faults"]] or ["No faults."])]
    return "\n".join(lines) + "\n"


def main():
    parser = argparse.ArgumentParser()
    commands = parser.add_subparsers(dest="check", required=True)
    one = commands.add_parser("disk")
    two = commands.add_parser("files")
    for command, names in ((one, ("zan", "old", "disk", "out")), (two, ("zan", "tag", "work", "out"))):
        for name in names:
            command.add_argument(name)
    args = parser.parse_args()
    out = pathlib.Path(args.out).resolve()
    out.mkdir(parents=True, exist_ok=True)
    result = {"check": args.check, "name": os.environ.get("FS", "") if args.check == "disk" else args.tag, "faults": []}
    try:
        {"disk": disk, "files": files}[args.check](args, result)
    except Failure as e:
        result["faults"].append(str(e))
    (out / "result.json").write_text(json.dumps(result, indent=1) + "\n")
    text = summary(result)
    print(text)
    if page := os.environ.get("GITHUB_STEP_SUMMARY"):
        with open(page, "a", encoding="utf-8") as file:
            file.write(text)
    if result["faults"]:
        sys.exit(1)


if __name__ == "__main__":
    main()
