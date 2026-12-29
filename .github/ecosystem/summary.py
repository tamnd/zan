"""Write the table of the weekly check, and fail if a project differs.

Usage: python -I summary.py DIR COUNT

DIR has one directory for each project, with the `result.json` of check.py.
With only one project, the download of the artifacts puts the file in DIR.
COUNT is the number of projects that ran.
"""

import json
import pathlib
import sys


def main():
    root = pathlib.Path(sys.argv[1])
    results = [json.loads(f.read_text()) for f in sorted([*root.glob("result.json"), *root.glob("*/result.json")])]
    results.sort(key=lambda r: (["different", "both fail", "skipped", "same"].index(r["result"]), r["project"].lower()))
    count = int(sys.argv[2])
    kinds = {kind: sum(r["result"] == kind for r in results) for kind in ("same", "both fail", "skipped", "different")}
    print(f"{count} projects: " + ", ".join(f"{n} {kind}" for kind, n in kinds.items()) + "\n")
    if len(results) != count:
        print(f"{count - len(results)} projects gave no result.\n")
    print("| Project | Commit | Lean | Result | Build files | Engine of zan | Note |\n| --- | --- | --- | --- | --- | --- | --- |")
    for r in results:
        notes = [r["why"]] if "why" in r else r["faults"][:3]
        if r.get("asked"):
            notes.append("zan asked before it compiled a library")
        if r.get("long tests"):
            notes.append("the tests take more than an hour, so only Lake ran them")
        if r.get("unstable"):
            notes.append(f"{len(r['unstable'])} files also differ between two builds of Lake")
        note = "; ".join(notes).replace("|", "/").replace("\n", " ")[:400]
        print(f"| {r['project']} | {r.get('commit', '')[:10]} | {r.get('lean', '')} | {r['result']} "
              f"| {r.get('files', '')} | {r.get('engine', '')[:120].replace('|', '/')} | {note} |")
    sys.exit(1 if kinds["different"] or len(results) != count else 0)


if __name__ == "__main__":
    main()
