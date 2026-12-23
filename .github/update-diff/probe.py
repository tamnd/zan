"""Compare the lakefile probe of zan with Lake on one project of the corpus.

Usage: python3 -I probe.py CORPUS_JSON PROJECT LAKE_DIFF ELAN_HOME WORK OUT

The packages are the project and each package of its committed manifest, at
its commit, with all files. LAKE_DIFF is the release build of the test
crates/zan-probe/tests/lake_diff.rs. It loads each package with the
toolchain of the project, compares the configuration with the answer of
Lake, and times the warm hit. The script writes one JSON file, OUT.
"""

import json
import os
import re
import subprocess
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from run import checkout, manifest, plain_name

LINE = re.compile(
    r"^(?P<name>\S+) \((?P<file>lakefile\.\w+)\): (?P<same>same|DIFFERENT) \| "
    r"(?P<how>probe|lake fallback) (?P<cold>\S+) \| lake (?P<lake>\S+) \| "
    r"warm hit (?P<warm>\S+) \| (?P<requires>\d+) requires$"
)
UNIT = {"ns": 1e-6, "\u00b5s": 1e-3, "ms": 1.0, "s": 1e3}


def millis(text):
    m = re.fullmatch(r"([0-9.]+)(ns|\u00b5s|ms|s)", text)
    return round(float(m[1]) * UNIT[m[2]], 4) if m else None


def main():
    corpus, name, lake_diff, elan_home, work, out = sys.argv[1:7]
    with open(corpus, encoding="utf-8") as f:
        project = next(p for p in json.load(f) if p["name"] == name)
    packages = os.path.join(work, "packages")
    root = "0-" + name.split("/")[1]
    checkout(project["url"], project["rev"], os.path.join(packages, root))
    want = {root: {"url": project["url"], "rev": project["rev"]}}
    for p in manifest(os.path.join(packages, root)).get("packages", []):
        n = plain_name(p["name"])
        into = os.path.join(packages, n)
        sub = p.get("subDir") or ""
        if p["type"] == "git":
            checkout(p["url"], p["rev"], into)
        else:
            # A package in a directory of the project: link to its files.
            os.symlink(os.path.join(packages, root, p["dir"]), into)
        want[n] = {"url": p.get("url") or p["dir"], "rev": p.get("rev") or project["rev"]}
        if sub not in ("", "."):
            os.rename(into, into + ".whole")
            os.symlink(os.path.join(into + ".whole", sub), into)
            want[n]["subDir"] = sub
    tc = project["toolchain"].replace("/", "--").replace(":", "---")
    env = dict(os.environ)
    env["ZAN_PROBE_TOOLCHAIN"] = os.path.join(elan_home, "toolchains", tc)
    env["ZAN_PROBE_CORPUS"] = packages
    env["ZAN_PROBE_TIMEOUT"] = "120"
    env["ZAN_PROBE_ONLY"] = ",".join(want)
    p = subprocess.run([lake_diff, "--ignored", "--nocapture"], env=env, check=False,
                       stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
    log = p.stdout.decode("utf-8", "replace")
    print(log)
    lines = log.splitlines()
    for n, w in want.items():
        d = os.path.join(packages, n)
        w["file"] = next((f for f in ("lakefile.lean", "lakefile.toml")
                          if os.path.isfile(os.path.join(d, f))), None)
        for i, line in enumerate(lines):
            m = LINE.match(line)
            if m and m["name"] == n:
                w.update(result=m["same"], how=m["how"], requires=int(m["requires"]),
                         warm_ms=millis(m["warm"]), cold=m["cold"], lake=m["lake"])
            elif line.startswith(f"{n}: "):
                w["result"] = "both fail" if "both fail" in line else "DIFFERENT"
            else:
                continue
            w["log"] = [line] + [x[:2000] for x in lines[i + 1:i + 30] if x.startswith(" ")]
            break
        else:
            # A package in a directory outside the project is not in its
            # repository, so Lake cannot load it either.
            w["result"] = "not compared" if os.path.isdir(d) else "absent"
    with open(out, "w", encoding="utf-8") as f:
        json.dump({"project": project, "exit": p.returncode, "packages": want,
                   "head": lines[:12]}, f, indent=1)


if __name__ == "__main__":
    main()
