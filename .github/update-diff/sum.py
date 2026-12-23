"""The verdict of update_diff from the result files of all projects.

Usage: python3 -I sum.py RESULTS_DIR PROJECT...

It prints Markdown. It exits with 1 if a case that zan did itself gave
another manifest than Lake, if a difference has no name, if the probe and
Lake differ, if a warm hit took 5 ms or more, or if a result is absent.
A case that Lake cannot do, a case that zan gave to the real Lake, and a
package that zan did not read with the probe have their own lines. They
count neither as a pass nor as a failure.
"""

import collections
import json
import os
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from run import name_it

WARM_LIMIT_MS = 5.0


def load(top, kind, project):
    path = os.path.join(top, f"{kind}-{project.replace('/', '__')}.json")
    try:
        with open(path, encoding="utf-8") as f:
            return json.load(f)
    except FileNotFoundError:
        return None


def cut(value, size=160):
    line = " ".join(str(value).split())
    return line if len(line) <= size else line[:size] + "..."


def where(d):
    return f"{d.get('package', d['where'])}: {d['path']}, {d['field']}"


def rules():
    here = os.path.dirname(os.path.abspath(__file__))
    with open(os.path.join(here, "rules.json"), encoding="utf-8") as f:
        return json.load(f)["rules"]


def updates(top, projects, bad):
    # The rules of this checkout, not the names in the results. So sum.py can
    # judge old results again after a change of the rules.
    all_rules = rules()
    spec = {r["id"]: r["spec"] for r in all_rules}
    groups = collections.defaultdict(list)
    names = collections.Counter()
    unnamed, seconds = [], collections.Counter()
    empty = packages = toolchains = 0
    moving = set()
    for p in projects:
        res = load(top, "update", p)
        if res is None or len(res["cases"]) != res["expected"]:
            n = 0 if res is None else len(res["cases"])
            bad.append(f"{p}: the update cases are not complete ({n} done)")
        for c in res["cases"] if res else []:
            label = f"{p}, {c['case']}"
            for side, r in c["runs"].items():
                seconds[side] += r["seconds"]
            for side in ("compat", "plain"):
                for d in c[side]["differences"]:
                    d["rule"] = name_it(d, side, c["hooks"], all_rules)
            if c["repeated"]:
                groups["repeated"].append(f"{label}: {cut(c['repeated'], 400)}")
            if not c["settled"]:
                groups["unsettled"].append(label)
                bad.append(f"{label}: upstream moved, or the network failed, in each try")
                continue
            lake = c["runs"]["lake"]
            if lake["exit"] != 0:
                last = [x for x in lake["output"].splitlines() if "error" in x][:1]
                groups["lake fails"].append(
                    f"{label}: lake exit {lake['exit']}, zan exit "
                    f"{c['runs']['compat']['exit']} and {c['runs']['plain']['exit']}, "
                    f"`{cut(last[0] if last else lake['output'][-160:])}`")
                continue
            if c["compat"]["delegated"] or c["plain"]["delegated"]:
                groups["delegated"].append(
                    f"{label}: manifest {'same' if c['compat']['manifest_same'] else 'DIFFERENT'}")
                if not c["compat"]["manifest_same"]:
                    bad.append(f"{label}: zan gave the work to Lake, and the manifest differs")
                continue
            if c["hooks"]:
                kind = "hooks"
            else:
                kind = "moved" if c["manifest_changed"] else "still"
                if kind == "moved":
                    moving.add(p)
                    packages += c.get("moved_packages", 0)
                    toolchains += c.get("toolchain_changed", False)
            groups[kind].append(label)
            empty += kind == "still" and c["packages"] == 0
            other = [d for d in c["compat"]["differences"] if d["rule"] is None]
            if c["compat"]["manifest_same"]:
                groups[kind + " same"].append(label)
            if not other:
                groups[kind + " all same"].append(label)
            for d in other:
                line = f"{label}, --lake-compat: {where(d)}: Lake `{cut(d['lake'])}`, zan `{cut(d['zan'])}`"
                bad.append(line + ("; " + cut("; ".join(d["why"]), 600) if "why" in d else ""))
            for d in c["plain"]["differences"]:
                names[d["rule"] or "NO NAME", d["where"] == "message"] += 1
                if d["rule"] is None:
                    line = f"{label}, plain: {where(d)}: Lake `{cut(d['lake'])}`, zan `{cut(d['zan'])}`"
                    unnamed.append(line + ("; " + cut("; ".join(d["why"]), 600) if "why" in d else ""))
            files = [d for d in c["plain"]["differences"] if d["where"] != "message"]
            lines = [d for d in c["plain"]["differences"] if d["where"] == "message"]
            if all(d["rule"] for d in files):
                groups[kind + " named"].append(label)
            if all(d["rule"] for d in lines):
                groups[kind + " lines"].append(label)
    n = {k: len(v) for k, v in groups.items()}
    titles = (("moved", "Cases where Lake changed the manifest"),
              ("still", "Cases where Lake did not change the manifest"),
              ("hooks", "Cases with hooks"))
    print("## 2.2, `zan update --lake-compat`, the cases that zan did itself\n")
    print("| | Cases | Same manifest bytes | All other files the same or named |\n|---|---|---|---|")
    for kind, title in titles:
        print(f"| {title} | {n.get(kind, 0)} | {n.get(kind + ' same', 0)} | {n.get(kind + ' all same', 0)} |")
    print(f"\nLake changed the manifest in {n.get('moved', 0)} cases of {len(moving)} projects. "
          f"It moved {packages} packages in them, and the toolchain in {toolchains} cases. "
          f"{empty} of the cases with no change have no packages.")
    print("\n## 2.3, plain `zan update`, the cases that zan did itself\n")
    print("| | Cases | Each difference in the exit code and the files has a name | Each other line of the output has a rule |\n|---|---|---|---|")
    for kind, title in titles:
        print(f"| {title} | {n.get(kind, 0)} | {n.get(kind + ' named', 0)} | {n.get(kind + ' lines', 0)} |")
    for head, text in (("Files", False), ("Lines of the output", True)):
        print(f"\n| {head}: rule | Place in the spec | Differences |\n|---|---|---|")
        for k, v in sorted(names.items()):
            if k[1] is text:
                print(f"| {k[0]} | {spec.get(k[0], 'none')} | {v} |")
    if unnamed:
        bad.append(f"{len(unnamed)} differences of plain `zan update` have no name")
        print("\nDifferences with no name, the first 100:\n")
        for x in unnamed[:100]:
            print(f"- {x}")
    for key, title in (("lake fails", "Cases that Lake cannot do"),
                       ("delegated", "Cases that zan gave to the real Lake"),
                       ("repeated", "Repeated cases"), ("unsettled", "Cases with no result")):
        print(f"\n### {title}: {n.get(key, 0)}\n")
        for x in groups[key]:
            print(f"- {x}")
    print("\nSeconds in all runs: " + ", ".join(f"{k} {v:.0f}" for k, v in seconds.items()) + ".")


def probes(top, projects, bad):
    count = collections.Counter()
    seen, warm, notes = set(), [], []
    for p in projects:
        res = load(top, "probe", p)
        if res is None:
            bad.append(f"{p}: no result of the probe")
            continue
        for name, w in res["packages"].items():
            how = w.get("how", "")
            label = f"{p}, {name}"
            key = (w.get("file") or "no lakefile", how or "-", w["result"])
            count[key] += 1
            if w["result"] in ("DIFFERENT", "not compared"):
                bad.append(f"{label}: probe {w['result']} ({key[0]}): {cut(w.get('log', ''), 800)}")
            if w["result"] == "both fail":
                notes.append(f"{label}: {cut(w.get('log', ''), 400)}")
            if w["result"] == "absent":
                notes.append(f"{label}: the directory {w['url']} is not in the repository of the project")
            if key[0] == "lakefile.lean" and how == "lake fallback":
                notes.append(f"{label}, {res['project']['toolchain']}: zan asked Lake")
            if how == "probe" and key[0] == "lakefile.lean":
                seen.add((w["url"], w["rev"], w.get("subDir"), res["project"]["toolchain"]))
                if w["warm_ms"] is None:
                    notes.append(f"{label}: no warm hit")
                else:
                    warm.append((w["warm_ms"], label))
    print("\n## 2.4, the probe of `lakefile.lean`\n")
    print("| File | Read by | Result | Comparisons |\n|---|---|---|---|")
    for k, v in sorted(count.items()):
        print(f"| {k[0]} | {k[1]} | {k[2]} | {v} |")
    print(f"\nDifferent pairs of a `lakefile.lean` package and a toolchain that the probe read: {len(seen)}.")
    if warm:
        warm.sort()
        slow = [f"{label}: {ms} ms" for ms, label in warm if ms >= WARM_LIMIT_MS]
        print(f"Warm hit, the median of 21 for each package: middle {warm[len(warm) // 2][0]} ms, "
              f"slowest {warm[-1][0]} ms ({warm[-1][1]}).")
        bad.extend(f"{x}, a slow warm hit" for x in slow)
    if notes:
        print("\nNot counted as a pass:\n")
        for x in notes:
            print(f"- {x}")


def main():
    top, projects = sys.argv[1], sys.argv[2:]
    bad = []
    print(f"# update_diff, {len(projects)} projects\n")
    updates(top, projects, bad)
    probes(top, projects, bad)
    print(f"\n## Failures: {len(bad)}\n")
    for x in bad:
        print(f"- {x}")
    sys.exit(1 if bad else 0)


if __name__ == "__main__":
    main()
