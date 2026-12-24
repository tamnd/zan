"""Compare the plan from the probe with the plan from `lake translate-config`.

Usage: python3 -I partial.py CORPUS_JSON PROJECT ZAN ZAN_DEV ELAN_HOME WORK OUT

The script gets the project at its commit, and gets its packages with
`lake env true`. If mathlib is in the workspace, it gets the build files of
mathlib with `zan cache get`, or with `lake exe cache get` if zan fails.
Then Lake builds the default targets for 25 minutes at most, so that the
traces of more modules are on the disk. A build that fails or stops is not
an error: the comparison uses the build files that are on the disk.

Then `zan-dev partial-diff` reads the workspace with the probe, and again
with `lake translate-config` for each package, and compares the answer for
each module. The script writes one JSON file, OUT, and always exits with 0
after it wrote the file. partial_sum.py makes the verdict.
"""

import json
import os
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from run import checkout, run

BUILD_TIMEOUT = 1500


def tail(text, lines=40):
    return text.splitlines()[-lines:]


def main():
    corpus, name, zan, zan_dev, elan_home, work, out = sys.argv[1:8]
    with open(corpus, encoding="utf-8") as f:
        project = next(p for p in json.load(f) if p["name"] == name)
    root = os.path.join(work, name.split("/")[1])
    checkout(project["url"], project["rev"], root)
    env = dict(os.environ)
    env["PATH"] = os.path.join(elan_home, "bin") + os.pathsep + env["PATH"]
    env["ELAN_HOME"] = elan_home
    result = {"project": project, "steps": {}}
    steps = result["steps"]

    def step(key, args, timeout):
        code, text, took = run(args, cwd=root, env=env, timeout=timeout)
        steps[key] = {"exit": code, "seconds": took, "log": tail(text)}
        print(f"::group::{key}: exit {code} after {took} s")
        print(text[-20000:])
        print("::endgroup::")
        return code

    step("packages", ["lake", "env", "true"], 1800)
    packages = os.path.join(root, ".lake", "packages")
    has_mathlib = name == "leanprover-community/mathlib4" or os.path.isdir(
        os.path.join(packages, "mathlib"))
    if has_mathlib and step("zan cache get", [zan, "cache", "get"], 1800) != 0:
        step("lake exe cache get", ["lake", "exe", "cache", "get"], 1800)
    # timeout stops the whole process group, with the Lean processes.
    step("lake build", ["timeout", "-k", "30", str(BUILD_TIMEOUT), "lake", "build"],
         BUILD_TIMEOUT + 120)
    tc = project["toolchain"].replace("/", "--").replace(":", "---")
    toolchain = os.path.join(elan_home, "toolchains", tc)
    code, text, took = run(
        [zan_dev, "partial-diff", root, "--toolchain", toolchain,
         "--tools", os.path.join(work, "tools"), "--json"],
        env=env, timeout=1800)
    print(text[-20000:])
    result["exit"] = code
    result["seconds"] = took
    diff = None
    for line in text.splitlines():
        if line.startswith("{"):
            try:
                diff = json.loads(line)
            except ValueError:
                pass
    result["diff"] = diff
    result["log"] = tail(text)
    with open(out, "w", encoding="utf-8") as f:
        json.dump(result, f, indent=1)


if __name__ == "__main__":
    main()
