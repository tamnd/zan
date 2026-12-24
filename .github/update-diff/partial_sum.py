"""Sum the results of partial.py.

Usage: python3 -I partial_sum.py RESULTS PROJECT...

It prints one Markdown table with a row for each project. It exits with 1
if a module of a project has another answer when Lake's `translate-config`
reads the lakefiles, or if a project has no result. A project where the
real Lake cannot get the packages (the step `packages`) has no comparison
and is no evidence, but it does not fail: zan cannot be compared with a
Lake that cannot load the workspace.
"""

import json
import os
import sys

SCAN = "so it may declare facets"


def row(name, path):
    try:
        with open(path, encoding="utf-8") as f:
            r = json.load(f)
    except FileNotFoundError:
        return f"| {name} | no result | | | | | | | | |", True
    d = r.get("diff")
    steps = r.get("steps", {})
    notes = [f"{k} exit {v['exit']}" for k, v in steps.items() if v["exit"] != 0]
    if d is None:
        last = " ".join(r.get("log", [])[-3:]).replace("|", "\\|")[:300]
        lake_failed = steps.get("packages", {}).get("exit", 0) != 0
        if lake_failed:
            notes.insert(0, "Lake cannot get the packages, so this is no evidence")
        return (f"| {name} | no comparison: {last} | | | | | | | | {'; '.join(notes)} |",
                not lake_failed)
    by_scan = sum(n for why, n in d["cannot_tell_by_reason"].items() if SCAN in why)
    others = {why: n for why, n in d["cannot_tell_by_reason"].items() if SCAN not in why}
    notes += [f"{n} cannot tell: {why}" for why, n in sorted(others.items())]
    if d.get("with_files", 0) == 0:
        notes.insert(0, "no module has files on disk, so this is no evidence")
    cells = [
        name, d["modules"], d.get("with_files", 0), d.get("equal_with_files", 0),
        d["equal"], d["cannot_tell"], d["different"],
        d["planned"], d["planned_cannot_tell"], by_scan,
        "; ".join(notes).replace("|", "\\|"),
    ]
    bad = d["different"] > 0 or d["planned_different"] > 0
    return "| " + " | ".join(str(c) for c in cells) + " |", bad


def main():
    results, projects = sys.argv[1], sys.argv[2:]
    print("| project | modules | with files | equal, with files | equal | cannot tell "
          "| different | planned | planned, cannot tell | cannot tell, by the scan | notes |")
    print("| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |")
    failed = []
    for name in projects:
        line, bad = row(name, os.path.join(results, name.replace("/", "__") + ".json"))
        print(line)
        if bad:
            failed.append(name)
    if failed:
        print()
        print("Failed: " + ", ".join(failed))
        sys.exit(1)


if __name__ == "__main__":
    main()
