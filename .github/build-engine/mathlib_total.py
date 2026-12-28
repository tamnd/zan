"""Add up the results of all parts of mathlib.py.

Usage: python -I mathlib_total.py DIR SHARDS PARTS LIMIT

DIR has the `result.json` of each part, at any depth. PARTS is the JSON list
of the parts that ran. The script prints a Markdown table, and fails when a
part is missing or has a fault. When all parts ran with no limit (LIMIT is
0), they must also be all modules together.
"""

import json
import pathlib
import sys


def main():
    folder, shards = pathlib.Path(sys.argv[1]), int(sys.argv[2])
    wanted, limit = set(json.loads(sys.argv[3])), int(sys.argv[4])
    whole = limit == 0 and wanted == set(range(1, shards + 1))
    faults, tags = [], {}
    for file in sorted(folder.rglob("result.json")):
        result = json.loads(file.read_text())
        tags.setdefault(result["tag"], {})[result["shard"]] = result
    if not tags:
        faults.append("no results")
    print("| Lean | Parts | Modules | Files | Faults | Unstable | Same files as the cache"
          " | Same depHash as the cache | Lake | zan | Most memory of Lake | Most memory of zan |")
    print("|---|---|---|---|---|---|---|---|---|---|---|---|")
    for tag, parts in sorted(tags.items()):
        rows = list(parts.values())
        missing = sorted(wanted - set(parts))
        if missing:
            faults.append(f"{tag}: no result of the parts {missing}")
        bad = [f"{tag} part {r['shard']}: {fault[:500]}" for r in rows for fault in r["faults"]]
        faults += bad
        modules = sum(r.get("modules", 0) for r in rows)
        if whole and not missing and modules != rows[0].get("all"):
            faults.append(f"{tag}: {modules} modules, not {rows[0].get('all')}")
        unstable = sorted(n for r in rows for n in r.get("unstable", {}))
        times = [sum(r.get("seconds", {}).get(side, 0) for r in rows) for side in ("lake", "zan")]
        peaks = [max(r.get("peak MiB", {}).get(side, 0) for r in rows) for side in ("lake", "zan")]
        print(f"| {tag} | {len(rows)} | {modules:,} | {sum(r.get('files', 0) for r in rows):,} | {len(bad)}"
              f" | {len(unstable)} | {sum(r.get('cache', {}).get('same files', 0) for r in rows):,}"
              f" | {sum(r.get('cache', {}).get('same depHash', 0) for r in rows):,}"
              f" | {times[0] / 3600:.1f} h | {times[1] / 3600:.1f} h"
              f" | {peaks[0]:,} MiB | {peaks[1]:,} MiB |")
        over = [sum(r.get("over the limit", {}).get(side, 0) for r in rows) for side in ("lake", "zan")]
        if any(over):
            print(f"\n{tag}: more memory than the limit for {over[0]:,} s with Lake and {over[1]:,} s with zan. zan is"
                  " over it only when a running module needed more than expected.\n")
        if unstable:
            print(f"\nLake itself does not write the same files each time for: {', '.join(unstable)}\n")
    for fault in faults:
        print(f"\nFAULT: {fault}")
    sys.exit(1 if faults else 0)


if __name__ == "__main__":
    main()
