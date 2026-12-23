"""Add up the results of the shards of run.py, as Markdown.

Usage: python3 -I summary.py DIR "SHARDS"

The exit status is 1 if a shard did not run all its scripts, or if a script
has a difference.
"""

import collections
import json
import pathlib
import sys


def table(title, left, counts):
    print(f"\n### {title}\n\n| {left} | Count |\n| --- | --- |")
    for key, n in counts.most_common():
        print(f"| {key.replace('|', '/')} | {n} |")


def main():
    results = []
    for path in sorted(pathlib.Path(sys.argv[1]).glob("*/scripts.jsonl")):
        results += [json.loads(line) for line in path.read_text(encoding="utf-8").splitlines()]
    want = sum(int(shard.split(":")[2]) for shard in sys.argv[2].split())
    bad = [r for r in results if r["faults"]]
    missed = [r for r in bad if any(f[1] == "MISSED" for f in r["faults"])]
    print("## Edit parity\n")
    print(f"- scripts: {len(results)} of {want}")
    print(f"- scripts with a difference: {len(bad)}")
    print(f"- of these, zan says up to date and Lake builds: {len(missed)}")
    print(f"- scripts in which zan cannot tell for a module or for the project: {sum(bool(r['cannot']) for r in results)}")
    print(f"- modules compared: {sum(r['modules'] for r in results)}")
    kinds, pairs, cannot = collections.Counter(), collections.Counter(), collections.Counter()
    for r in results:
        kinds.update(e[1] for e in r["edits"])
        pairs.update(r["pairs"])
        cannot.update(r["cannot"])
    table("zan and Lake, for each module", "Run: zan / Lake", pairs)
    table("Cannot tell", "Reason", cannot)
    table("Edits", "Kind", kinds)
    if bad:
        print("\n### Differences\n")
    for r in bad:
        short = r.get("short", {"edits": [e[0] for e in r["edits"]], "said": r["edits"], "faults": r["faults"]})
        print(f"- `{r['corpus']} --first {r['seed']} --count 1 --edits {','.join(map(str, short['edits']))}`")
        for e in short["said"]:
            print(f"  - edit {e[0]}: {e[2]}")
        for f in short["faults"][:4]:
            print(f"  - **{f[1]}** [{f[0]}] {f[2]}: {f[3]}")
    return 1 if bad or len(results) != want else 0


if __name__ == "__main__":
    sys.exit(main())
