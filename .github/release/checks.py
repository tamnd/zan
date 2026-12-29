"""Start the checks of a release, and show their state.

Usage: python3 checks.py list
       python3 checks.py start REF FILE [--all | --only NAME...]
       python3 checks.py state FILE

Each release needs the checks marked "each release" in CHECKS. Before 1.0,
every exit criterion of the milestones M1 to M5 must pass again on the release
candidate, and `--all` starts the checks for all of them.

REF is a branch or a tag on GitHub, and must not move while the checks start:
use a tag or a branch that nobody pushes to. The script writes the commit and
the runs to FILE, so that `state` shows these runs and no others. To repeat a
check, use `start` with the same FILE and `--only NAME`.

`state` prints a table for the release issue. It exits with 1 while a run is
open, after one failed, or while an issue has the label `release-blocker` or
`P0`. For a release with checks of `--all`, an open `P1` and a median time to
correct a `P1` of 7 days or more also give 1. It also shows the nightly runs of the last week that failed: a person must make
sure that each of their faults is corrected. Some workflows measure a time and do not judge it:
the table says which numbers to read in the run and what the limit is.

The script needs `gh`, with the right to start workflows.
"""

import argparse
import datetime
import json
import pathlib
import statistics
import subprocess
import sys
import time

REPO = "tamnd/zan"
# Criterion 6.3: the days that count, and the limit for the median time to correct a P1.
QUARTER = 90
FIX_DAYS = 7
EDITS = "multi:{0}:40 native:{0}:40 exe:{0}:20 gate:{0}:40 batteries:{0}:10"


def edits(seed):
    """Random edit scripts on each system, with new seeds."""
    systems = (("ubuntu-latest", EDITS), ("macos-latest", EDITS), ("windows-latest", EDITS.rsplit(" ", 1)[0]))
    return "; ".join(f"{system} v4.37.1 v4.36.0 v4.37.0 {text.format(seed + 1000 * n)}"
                     for n, (system, text) in enumerate(systems))


def replays(seed):
    """12,000 requests: Mathlib, Batteries, and a project with many changes."""
    return " ".join([*(f"mathlib:{seed + n}:1000" for n in range(6)), *(f"batteries:{seed + n}:1000" for n in range(3)),
                     *(f"multi:{seed + n}:1000" for n in range(3))])


# Name, workflow, needed for each release, criteria, what a person must read,
# inputs. A seed is the number of the day, so each release has new ones.
DAY = int(time.time()) // 86400
CHECKS = {
    "ci": ("ci.yml", True, "1.1 1.5 1.8 1.10 1.11 2.1 2.4 3.6", "", {}),
    "trace-diff": ("trace-diff.yml", True, "3.1 3.2 3.3", "3.3: no-op `zan build` < 15 ms, all of Mathlib < 75 ms", {}),
    "engine-real": ("build-engine-real.yml", True, "4.1 4.2", "", {}),
    "engine-jobs": ("build-engine-jobs.yml", True, "4.3", "", {}),
    "mathlib": ("mathlib-parity.yml", True, "4.1 4.2 4.3", "4.3: time of zan <= 1.03 times the time of Lake", {}),
    "pack": ("pack.yml", True, "5.4", "", {}),
    "pool": ("pool.yml", True, "5.1 5.2",
             "5.1: <= 150 MiB for each more worker; 5.2: >= 5 times one REPL for each command", {}),
    "vendor": ("vendor.yml", True, "", "", {}),
    "rebuild": ("rebuild.yml", True, "", "", {}),
    "fuzz": ("fuzz.yml", True, "", "", {"seconds": "3000"}),
    "stress": ("stress.yml", True, "1.9 3.6 6.5", "", {"seconds": "7200", "crash-kills": "100"}),
    "new-project": ("new-project.yml", True, "1.3 2.5 2.8", "", {}),
    "ecosystem": ("ecosystem.yml", True, "6.2", "", {}),
    "vscode": ("vscode-flows.yml", True, "1.2", "", {}),
    "bench": ("bench.yml", True, "1.4 1.5 1.6 1.7 3.4",
              ("1.4: repeated `cache get` < 20 ms; 1.5: cold `cache get` < 30 s; 1.6: `lake env` < 5 ms and < 15 MB; "
               "1.7 and 3.4: repeated `setup-file` < 5 ms, all of Mathlib < 25 ms"),
              {"env-runs": "200"}),
    "unpack-kill": ("unpack-kill.yml", False, "1.5", "", {}),
    "replay": ("replay.yml", False, "1.7 3.4", "", {"shards": replays(DAY)}),
    "update-diff": ("update-diff.yml", False, "2.2 2.3 2.4", "", {}),
    "upgrade-kill": ("upgrade-kill.yml", False, "2.6", "", {}),
    "edit-parity": ("edit-parity.yml", False, "3.2 3.5", "", {"sets": edits(DAY * 10_000 % 900_000_000)}),
    "trace-bytes": ("trace-bytes.yml", False, "3.1", "", {}),
    "object-cache": ("object-cache.yml", False, "4.4", "", {}),
    "build-engine": ("build-engine.yml", False, "4.1 4.2 4.5", "", {}),
    "images": ("images.yml", False, "5.3", "5.3: one more project < 50 MB", {}),
}
NIGHTLY = ("fuzz.yml", "stress.yml")
ELSEWHERE = {"2.7": "the speed table in `docs/speed.md` of tamnd/setup-zan"}


def gh(*args):
    done = subprocess.run(["gh", *args], text=True, capture_output=True, check=False)
    if done.returncode != 0:
        sys.exit(f"gh {' '.join(args[:3])} failed:\n{done.stderr[-2000:]}")
    return done.stdout


def list_checks():
    print("| Check | Workflow | Criteria | Each release |\n|---|---|---|---|")
    for name, (workflow, each, criteria, _, _) in CHECKS.items():
        print(f"| {name} | {workflow} | {criteria.replace(' ', ', ') or 'none'} | {'yes' if each else 'no'} |")
    for criterion, place in ELSEWHERE.items():
        print(f"| not here | {place} | {criterion} | no |")


def start(ref, file, names):
    commit = gh("api", f"repos/{REPO}/commits/{ref}", "-q", ".sha").strip()
    state = json.loads(file.read_text()) if file.exists() else {"commit": commit, "runs": {}}
    if state["commit"] != commit:
        sys.exit(f"{ref} is at {commit}, but {file} has the runs of {state['commit']}")
    for name in names:
        workflow, _, _, _, inputs = CHECKS[name]
        body = {"ref": ref, "inputs": {"zan-ref": commit, **inputs} if name == "replay" else inputs}
        answer = subprocess.run(
            ["gh", "api", "-X", "POST", f"repos/{REPO}/actions/workflows/{workflow}/dispatches", "--input", "-"],
            input=json.dumps({**body, "return_run_details": True}), text=True, capture_output=True, check=False,
        )
        if answer.returncode != 0:
            sys.exit(f"{workflow} did not start:\n{answer.stderr[-2000:]}")
        run = json.loads(answer.stdout)["workflow_run_id"]
        state["runs"][name] = run
        # After each one: a run that started must not get lost.
        file.write_text(json.dumps(state, indent=1) + "\n")
        print(f"{name}: https://github.com/{REPO}/actions/runs/{run}", flush=True)


def issues(label, state):
    fields = "number,title,url,createdAt,closedAt,stateReason"
    return json.loads(gh("issue", "list", "-R", REPO, "-l", label, "-s", state, "-L", "1000", "--json", fields))


def bugs(strict):
    """Whether the open issues and the time to correct a P1 permit the release (criterion 6.3)."""
    good = True
    seen = set()
    for label, stops in (("release-blocker", True), ("P0", True), ("P1", strict)):
        for issue in issues(label, "open"):
            good &= not stops
            if issue["number"] not in seen:
                what = "Stops the release" if stops else "Open, stops 1.0"
                print(f"\n{what}: {label} [#{issue['number']} {issue['title']}]({issue['url']})")
            seen.add(issue["number"])
    days = fix_days(issues("P1", "closed"), datetime.datetime.now(datetime.timezone.utc))
    if not days:
        print(f"\nNo P1 was corrected in the last {QUARTER} days")
        return good
    median = statistics.median(days)
    print(f"\nP1 corrected in the last {QUARTER} days: {len(days)}, median {median:.1f} days (must be less than {FIX_DAYS})")
    return good and (median < FIX_DAYS or not strict)


def fix_days(closed, now):
    """The days from the report to the correction, of each issue that was corrected in the last quarter."""
    days = []
    for issue in closed:
        start, end = (datetime.datetime.fromisoformat(issue[key]) for key in ("createdAt", "closedAt"))
        if issue["stateReason"] == "COMPLETED" and now - end <= datetime.timedelta(days=QUARTER):
            days.append((end - start) / datetime.timedelta(days=1))
    return days


def nightly():
    """The nightly runs of the last week that did not pass."""
    since = time.strftime("%Y-%m-%d", time.gmtime(time.time() - 7 * 86400))
    for workflow in NIGHTLY:
        runs = json.loads(gh("api", f"repos/{REPO}/actions/workflows/{workflow}/runs?event=schedule"
                             f"&status=completed&per_page=100&created=%3E%3D{since}"))["workflow_runs"]
        bad = [run for run in runs if run["conclusion"] != "success"]
        print(f"\n{workflow}: {len(runs)} nightly runs since {since}, {len(bad)} did not pass")
        for run in bad:
            print(f"- [{run['conclusion']} at {run['head_sha'][:8]}]({run['html_url']}): is each fault corrected?")


def show(file):
    state = json.loads(file.read_text())
    good = True
    print(f"Commit {state['commit']}\n\n| Check | Criteria | Result | Read in the run |\n|---|---|---|---|")
    for name, run in state["runs"].items():
        _, _, criteria, read, _ = CHECKS[name]
        now = json.loads(gh("api", f"repos/{REPO}/actions/runs/{run}"))
        if now["head_sha"] != state["commit"]:
            result = f"WRONG COMMIT {now['head_sha'][:8]}"
        elif now["status"] != "completed":
            result = now["status"].replace("_", " ")
        else:
            result = {"success": "passed"}.get(now["conclusion"], now["conclusion"].upper())
        good &= result == "passed"
        print(f"| {name} | {criteria.replace(' ', ', ')} | [{result}]({now['html_url']}) | {read} |")
    known = {c for name in state["runs"] for c in CHECKS[name][2].split()}
    every = {c for check in CHECKS.values() for c in check[2].split()} | ELSEWHERE.keys()
    if left := sorted(every - known, key=lambda c: [int(x) for x in c.split(".")]):
        print(f"\nCriteria with no run here: {', '.join(left)}")
    nightly()
    return bugs(strict=any(not CHECKS[name][1] for name in state["runs"])) and good


def main():
    parser = argparse.ArgumentParser()
    commands = parser.add_subparsers(dest="command", required=True)
    commands.add_parser("list")
    one = commands.add_parser("start")
    one.add_argument("ref")
    one.add_argument("file", type=pathlib.Path)
    which = one.add_mutually_exclusive_group()
    which.add_argument("--all", action="store_true")
    which.add_argument("--only", nargs="+", choices=CHECKS, metavar="NAME")
    commands.add_parser("state").add_argument("file", type=pathlib.Path)
    args = parser.parse_args()
    if args.command == "list":
        list_checks()
    elif args.command == "start":
        start(args.ref, args.file, args.only or [n for n, check in CHECKS.items() if args.all or check[1]])
    elif not show(args.file):
        sys.exit(1)


if __name__ == "__main__":
    main()
