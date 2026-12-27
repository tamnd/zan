"""Add up the results of the shards of run.py, as Markdown.

Usage: python3 -I summary.py DIR "SHARDS"

The exit status is 1 if a shard did not run all its scripts, if a script has
a difference, or if zan does not know the Lake of a tag.
"""

import collections
import json
import pathlib
import re
import sys


def table(title, left, counts):
    print(f"\n### {title}\n\n| {left} | Count |\n| --- | --- |")
    for key, n in counts.most_common():
        print(f"| {key.replace('|', '/')} | {n} |")


RUNS = {
    "no-build": "`lake build --no-build` after the edits",
    "build": "`lake build` after the edits",
    "after": "`lake build --no-build` after that build",
}
CANNOT = ("mismatch", "unknown", "new files", "no plan")


def verdict(result):
    """The answer for the script: one of the five lines of the table."""
    if result["faults"]:
        return "different decision"
    unsure = [k for k in result["cannot"] if not k.startswith("not planned: ")]
    if unsure and all(k.startswith("may build: ") for k in unsure):
        return "cannot tell, only \"may build\""
    if unsure:
        return "cannot tell"
    if result["unreached"]:
        return "same decision, but a failed build did not reach a module that zan says is up to date"
    return "same decision"


def modules(results, run):
    """The answers for the modules in one of the runs of Lake."""
    out = collections.Counter()
    for r in results:
        faults = [f for f in r["faults"] if f[0] == run and f[2] != "-" and ":" not in f[2]]
        out["different"] += len({f[2] for f in faults})
        for key, n in r["pairs"].items():
            if key.startswith(f"{run}: "):
                says, lake = key.removeprefix(f"{run}: ").split(" / ")
                if says in CANNOT:
                    says = "cannot"
                elif says != "may_build":
                    says = "not reached" if lake == "not reached" else "same"
                out[says] += n
        # A fault is also in the pairs, there in another column.
        for text in {f[2]: f[3] for f in faults}.values():
            stopped = text.endswith(("Lake: no job line", "Lake: Ran", "Lake: Running"))
            out["may_build" if text.startswith("zan: may_build,") else "not reached" if stopped else "same"] -= 1
    return out


def tests(result):
    """If the edits of the script changed what Lake does."""
    did = any(k.startswith("build: ") and k.endswith(("/ builds", "/ restores")) for k in result["pairs"])
    files = result["files"].get("build", {})
    return did or result["status"] != 0 or any(k.endswith(("/ builds", "/ restores")) for k in files)


def packages_first(result):
    """If Lake changes the packages before it builds, so zan cannot tell."""
    return any(k == "unknown: checkout" or k.startswith("no plan: zan cannot tell what Lake builds")
               for k in result["cannot"])


def native_files(results):
    """The answers for the object files, static libraries and executables."""
    print("\n### C. The object files, static libraries and executables\n")
    print("| Run of Lake | File: zan / Lake | Files |\n| --- | --- | --- |")
    for run, text in RUNS.items():
        count = collections.Counter()
        for r in results:
            count.update(r["files"].get(run, {}))
        for key, n in count.most_common():
            print(f"| {text} | {key} | {n} |")


def projects(results):
    """The decision for the project as a whole."""
    same, text = collections.Counter(), collections.Counter()
    for r in results:
        zan, lake = r["project"]["no-build"]
        if "every module is up to date" in zan and lake == "work":
            answer = "different"
        elif zan not in ("work", "nothing"):
            answer = "cannot tell"
        elif zan == lake or (zan == "work" and lake != "nothing"):
            answer = "equal"
        else:
            answer = "different"
        same[answer] += 1
        text[answer, zan, lake] += 1
    print("\n### A. The project: does zan say \"nothing to build\" exactly when Lake builds nothing?\n")
    print("| Answer | Scripts |\n| --- | --- |")
    for name in ("equal", "different", "cannot tell"):
        print(f"| {name} | {same[name]} |")
    print("\n| Answer | zan plan | lake build --no-build | Scripts |\n| --- | --- | --- | --- |")
    for (answer, zan, lake), n in sorted(text.items(), key=lambda x: (x[0][0], -x[1])):
        print(f"| {answer} | {zan} | {lake} | {n} |")
    idle = [r for r in results if "every module is up to date" in r["project"]["no-build"][0]]
    kinds = collections.Counter()
    for r in idle:
        jobs = {re.sub(r"^.*:", "", job) for job in r["others"].get("build", ())}
        kinds[", ".join(sorted(jobs)) or "nothing"] += 1
    print("\nThe scripts where zan says that every module is up to date, and does not plan the rest:\n")
    print("| What the full build of Lake built or restored that is not a module job | Scripts |\n| --- | --- |")
    for text, n in kinds.most_common():
        print(f"| {text} | {n} |")


def gate(results):
    """The build gate: when it stops, and when Lake builds a dependency."""
    cases = collections.Counter(r["gate"] for r in results if r.get("gate"))
    if cases:
        table("The build gate with `lake build`", "The gate, and what the real Lake does with the dependencies", cases)


def idle(results):
    """`zan build` with nothing to do: who answers."""
    names = {"idle": "Before the build, if the plan has no work", "idle-after": "After the build"}
    cases = collections.Counter(f"{names[k]}: {who}" for r in results for k, who in r.get("idle", {}).items())
    if cases:
        table("`zan build` again: who answers", "When, and who", cases)


def decisions(results):
    """The tables for some of the scripts."""
    missed = [r for r in results if any(f[1] == "MISSED" for f in r["faults"])]
    print(f"\n- scripts: {len(results)}")
    print(f"- of these, Lake makes or restores a file, or fails: {sum(map(tests, results))}")
    print(f"- zan says up to date and Lake builds, the worst fault: {len(missed)} scripts")
    projects(results)
    print("\n### B. The modules, by script\n\n| zan plan and Lake | Scripts |\n| --- | --- |")
    for name, n in collections.Counter(map(verdict, results)).most_common():
        print(f"| {name} | {n} |")
    print("\n### B. The modules\n")
    print("| Run of Lake | Same | Different | May build | zan cannot tell | Lake did not reach it |")
    print("| --- | --- | --- | --- | --- | --- |")
    for run, text in RUNS.items():
        n = modules(results, run)
        print(f"| {text} | {n['same']} | {n['different']} | {n['may_build']} | {n['cannot']} | {n['not reached']} |")
    native_files(results)
    print("\n### Cannot tell\n\n| Reason | Entries | Scripts |\n| --- | --- | --- |")
    entries, scripts = collections.Counter(), collections.Counter()
    for r in results:
        entries.update(r["cannot"])
        scripts.update(r["cannot"].keys())
    for key, n in entries.most_common():
        print(f"| {key.replace('|', '/')} | {n} | {scripts[key]} |")


def main():
    results = []
    for path in sorted(pathlib.Path(sys.argv[1]).rglob("scripts.jsonl")):
        results += [json.loads(line) for line in path.read_text(encoding="utf-8").splitlines()]
    want = sum(int(shard.split(":")[2]) for shard in sys.argv[2].split())
    bad = [r for r in results if r["faults"]]
    print(f"## Edit parity\n\n{len(results)} of {want} scripts ran.")
    decisions(results)
    may = collections.Counter()
    for r in results:
        for key, n in r["pairs"].items():
            if key.startswith("build: may_build / "):
                may[key.split(" / ")[1]] += n
    gate(results)
    idle(results)
    print(f"""
"Lake did not reach it": the build stopped before the module, so Lake made no decision.
In {sum(bool(r["unreached"]) for r in results)} scripts zan says that such a module is up to date.

"May build": an import of the module builds first, and only its new files tell if the module builds too.
Of {sum(may.values())} entries in the full build, Lake built {may["builds"]}, kept {may["fresh"]}, \
restored {may["restores"]} and did not reach {may["not reached"]}.""")
    print("\n## Without the scripts where Lake changes a package first")
    decisions([r for r in results if not packages_first(r)])
    print("\n## Details of all scripts")
    kinds, pairs = collections.Counter(), collections.Counter()
    for r in results:
        kinds.update(e[1] for e in r["edits"])
        pairs.update(r["pairs"])
    table("zan and Lake, for each module", "Run: zan / Lake", pairs)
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
    untested = sum("unknown: untested-lake" in r["cannot"] for r in results)
    if untested:
        print(f"\nIn {untested} scripts zan does not know the Lake of the project (untested-lake), so this run shows little.")
    return 1 if bad or untested or len(results) != want else 0


if __name__ == "__main__":
    sys.exit(main())
