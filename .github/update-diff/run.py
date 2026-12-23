"""Compare `zan update` with the real `lake update` on one project.

Usage: python3 -I run.py CORPUS_JSON PROJECT ZAN WORK OUT [CASE...]

The cases of a project are the update of all packages, and the update of
each direct dependency in its committed manifest. For each case, the script
makes three clean copies of the project, and runs `lake update` through
elan, `zan update --lake-compat` and plain `zan update`. Then it compares
the manifest, `lean-toolchain`, the packages and all other files.

Most committed manifests are up to date, so these cases prove little. The
second pass starts from an older state, `older` in the corpus file, so that
Lake must move packages. The state is the lake-manifest.json of an older
commit of the project (`rev`), or the committed manifest with an older commit
of each named package (`revs`). The lakefile stays, as when a user edits the
lakefile and then runs the update. The cases are the update of all packages,
and of each direct dependency that has another commit in the older state. If
the older commit has another toolchain, there is one more case that starts
from that `lean-toolchain` too, so that the update must also move it.

zan runs with `--no-hooks`, because the hooks of zan run the real Lake,
which writes the manifest again and can hide a mistake of zan. A project
with `hooks` in the corpus file also gets one case with the hooks: with the
hooks of its packages (`packages`), or also with a hook that the script adds
to the lakefile.lean of the project (`added`). That hook adds a line to
hook-ran.txt, so the file shows how many times it ran.

The path of the project directory is PROJECT in each output.

Upstream can move between two runs. So the script reads the refs of the
direct dependencies before and after a case. If they moved, or if a new
remote appeared, it repeats the case.

The rules in rules.json name the differences that are documented. The
script writes one JSON file, OUT, and always exits with 0 after it wrote
the file. sum.py makes the verdict.
"""

import hashlib
import json
import os
import re
import shutil
import stat
import subprocess
import sys
import time

HOOK = b"""
post_update pkg do
  let h \xe2\x86\x90 IO.FS.Handle.mk (pkg.dir / "hook-ran.txt") .append
  h.putStrLn "ran"
"""
TRIES = 3
TIMEOUT = 2400
ANSI = re.compile(r"\x1b\[[0-9;?]*[A-Za-z]")
NETWORK = re.compile(
    r"Could not resolve host|early EOF|RPC failed|timed out|Connection reset"
    r"|HTTP (429|5\d\d)|returned error: (429|5\d\d)|unexpected disconnect"
)
DELEGATED = "so it runs the `lake update` of the toolchain"


def run(args, cwd=None, env=None, timeout=TIMEOUT):
    start = time.monotonic()
    try:
        p = subprocess.run(
            args, cwd=cwd, env=env, timeout=timeout, stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE, stderr=subprocess.STDOUT, check=False,
        )
        code, out = p.returncode, p.stdout
    except subprocess.TimeoutExpired as e:
        code, out = -1, (e.stdout or b"") + b"\nupdate_diff: stopped, too long\n"
    text = ANSI.sub("", out.decode("utf-8", "replace"))
    return code, text, round(time.monotonic() - start, 1)


def git(*args, cwd=None):
    code, out, _ = run(["git", *args], cwd=cwd)
    return out.strip() if code == 0 else None


def checkout(url, rev, into):
    """The files of one commit, without its history."""
    os.makedirs(into)
    for args in (
        ["init", "-q"],
        ["remote", "add", "origin", url],
        ["fetch", "-q", "--depth", "1", "origin", rev],
        ["checkout", "-q", "--detach", "FETCH_HEAD"],
    ):
        for attempt in range(3):
            code, out, _ = run(["git", *args], cwd=into)
            if code == 0:
                break
            time.sleep(5 * (attempt + 1))
        if code != 0:
            raise RuntimeError(f"git {args[0]} of {url} at {rev}: {out}")


def read(path):
    try:
        with open(path, "rb") as f:
            return f.read()
    except FileNotFoundError:
        return None


def manifest(project):
    data = read(os.path.join(project, "lake-manifest.json"))
    return json.loads(data) if data else {}


def plain_name(name):
    return name.replace("\u00ab", "").replace("\u00bb", "")


def direct(man):
    return [p for p in man.get("packages", []) if not p.get("inherited")]


def remotes(*manifests):
    """The URL and the revision of each direct Git dependency."""
    found = set()
    for man in manifests:
        for p in direct(man):
            if p.get("type") == "git":
                found.add((p["url"], p.get("inputRev") or ""))
    return found


def refs(wanted):
    """The commit of each wanted ref on its remote."""
    out = {}
    for url, rev in sorted(wanted):
        names = ["HEAD"]
        if rev:
            names += [f"refs/heads/{rev}", f"refs/tags/{rev}", f"refs/tags/{rev}^{{}}"]
        for attempt in range(3):
            code, text, _ = run(["git", "ls-remote", url, *names], timeout=120)
            if code == 0:
                break
            time.sleep(5 * (attempt + 1))
        out[f"{url} {rev}"] = sorted(text.split("\n")) if code == 0 else f"failed: {text}"
    return out


def describe(path):
    st = os.lstat(path)
    if stat.S_ISLNK(st.st_mode):
        return "link to " + os.readlink(path)
    if not stat.S_ISREG(st.st_mode):
        return "special file"
    with open(path, "rb") as f:
        digest = hashlib.file_digest(f, "sha256").hexdigest()
    return f"{stat.S_IMODE(st.st_mode) & 0o111 and 'x' or '-'} {digest}"


def files(top, skip):
    """The content of each file below `top`, by relative path."""
    out = {}
    for base, dirs, names in os.walk(top):
        rel = os.path.relpath(base, top)
        keep = []
        for d in dirs:
            path = os.path.normpath(os.path.join(rel, d))
            if d == ".git" or path in skip:
                continue
            if os.path.islink(os.path.join(base, d)):
                names.append(d)
            else:
                keep.append(d)
        dirs[:] = keep
        for n in names:
            if n != ".git":
                out[os.path.normpath(os.path.join(rel, n))] = describe(os.path.join(base, n))
    return out


def clone_kind(pkg):
    """How the clone stores its objects. The commit and the URL are apart."""
    if not os.path.isdir(os.path.join(pkg, ".git")):
        return "no clone"
    words = []
    if git("rev-parse", "--is-shallow-repository", cwd=pkg) == "true":
        words.append("shallow")
    if git("config", "--get", "remote.origin.promisor", cwd=pkg) == "true":
        words.append("partial")
    if os.path.exists(os.path.join(pkg, ".git/objects/info/alternates")):
        words.append("alternates")
    words.append("detached" if git("symbolic-ref", "-q", "HEAD", cwd=pkg) is None else "on a branch")
    words.append(f"{len(git('config', '--list', '--local', cwd=pkg).splitlines())} settings")
    words.append(f"{len((git('for-each-ref', cwd=pkg) or '').splitlines())} refs")
    return ", ".join(words)


def state(project):
    """All that an update can change in a project."""
    try:
        man = manifest(project)
    except ValueError as e:
        man = {"broken": str(e)}
    pdir = os.path.normpath(man.get("packagesDir") or ".lake/packages")
    packages = {}
    top = os.path.join(project, pdir)
    for name in sorted(os.listdir(top)) if os.path.isdir(top) else []:
        pkg = os.path.join(top, name)
        if os.path.isdir(pkg):
            packages[name] = {
                "commit": git("rev-parse", "HEAD", cwd=pkg),
                "url": git("config", "--get", "remote.origin.url", cwd=pkg),
                "clone": clone_kind(pkg),
                "files": files(pkg, set()),
            }
    return {
        "manifest": read(os.path.join(project, "lake-manifest.json")),
        "toolchain": read(os.path.join(project, "lean-toolchain")),
        "files": files(project, {pdir}),
        "packages": packages,
        "parsed": man,
    }


def text(data):
    return "absent" if data is None else data.decode("utf-8", "replace")


def difference(where, path, field, lake, zan, package=None):
    d = {"where": where, "path": path, "field": field, "lake": lake, "zan": zan}
    if package:
        d["package"] = package
    return d


def file_differences(where, lake, zan, package=None):
    out = []
    for path in sorted(lake.keys() | zan.keys()):
        a, b = lake.get(path, "absent"), zan.get(path, "absent")
        if a != b:
            out.append(difference(where, path, "file", a, b, package))
    return out


def manifest_fields(a, b):
    """The fields that differ, to find the cause of a difference."""
    a, b = json.loads(a), json.loads(b)
    out = []
    for k in sorted(a.keys() | b.keys()):
        if k != "packages" and a.get(k) != b.get(k):
            out.append(f"{k}: lake {a.get(k)!r}, zan {b.get(k)!r}")
    pa = [p["name"] for p in a.get("packages", [])]
    pb = [p["name"] for p in b.get("packages", [])]
    if pa != pb:
        out.append(f"packages: lake {pa}, zan {pb}")
    zan = {p["name"]: p for p in b.get("packages", [])}
    for p in a.get("packages", []):
        q = zan.get(p["name"])
        for k in sorted(p.keys() | q.keys()) if q else []:
            if p.get(k) != q.get(k):
                out.append(f"{p['name']}.{k}: lake {p.get(k)!r}, zan {q.get(k)!r}")
    return out or ["the values are the same, the bytes differ"]


def compare(lake, zan):
    out = []
    if lake["manifest"] != zan["manifest"]:
        try:
            why = manifest_fields(lake["manifest"], zan["manifest"])
        except (TypeError, ValueError):
            why = ["one of the two is absent or no JSON"]
        d = difference("project", "lake-manifest.json", "bytes",
                       text(lake["manifest"]), text(zan["manifest"]))
        d["why"] = why
        out.append(d)
    a, b = lake["toolchain"], zan["toolchain"]
    if a != b:
        if a is not None and b is not None and a.rstrip(b"\n") == b.rstrip(b"\n"):
            ends = ["yes" if x.endswith(b"\n") else "no" for x in (a, b)]
            out.append(difference("project", "lean-toolchain", "final newline", *ends))
        else:
            out.append(difference("project", "lean-toolchain", "bytes", text(a), text(b)))
    drop = ("lake-manifest.json", "lean-toolchain")
    fa, fb = ({k: v for k, v in s["files"].items() if k not in drop} for s in (lake, zan))
    out += file_differences("project", fa, fb)
    pa, pb = lake["packages"], zan["packages"]
    for name in sorted(pa.keys() | pb.keys()):
        if name not in pa or name not in pb:
            out.append(difference("package", ".", "directory",
                                  "present" if name in pa else "absent",
                                  "present" if name in pb else "absent", name))
            continue
        for field in ("commit", "url"):
            if pa[name][field] != pb[name][field]:
                out.append(difference("package", ".git", field, pa[name][field], pb[name][field], name))
        if pa[name]["clone"] != pb[name]["clone"]:
            out.append(difference("package", ".git", "clone", pa[name]["clone"], pb[name]["clone"], name))
        out += file_differences("package", pa[name]["files"], pb[name]["files"], name)
    return out


def message_differences(lake, zan):
    a = list(dict.fromkeys(x.strip() for x in lake.splitlines() if x.strip()))
    b = list(dict.fromkeys(x.strip() for x in zan.splitlines() if x.strip()))
    return [difference("message", "output", "only in Lake", x, "absent") for x in a if x not in b] + [
        difference("message", "output", "only in zan", "absent", x) for x in b if x not in a
    ]


def name_it(diff, mode, hooks, rules):
    """The first rule that matches the difference, or None."""
    for r in rules:
        if mode not in r["modes"] or (r.get("hooks") and not hooks):
            continue
        if all(
            re.fullmatch(r[k], str(diff[k]), re.DOTALL)
            for k in ("where", "path", "field", "lake", "zan")
            if k in r
        ):
            return r["id"]
    return None


def moves(old, new):
    """The number of packages with another commit in the new manifest."""
    old, new = ({p["name"]: p.get("rev") for p in json.loads(m or b"{}").get("packages", [])}
                for m in (old, new))
    return sum(new[n] != old.get(n) for n in new)


def older_state(project, base):
    """The files of the older state of a project, and its toolchain."""
    older = project.get("older")
    if not older:
        return {}, {}
    if "revs" in older:
        man = manifest(base)
        for p in man["packages"]:
            p["rev"] = older["revs"].get(p["name"], p["rev"])
        return {"lake-manifest.json": json.dumps(man, indent=1).encode() + b"\n"}, {}
    for attempt in range(3):
        code, out, _ = run(["git", "fetch", "-q", "--depth", "1", "origin", older["rev"]], cwd=base)
        if code == 0:
            break
        time.sleep(5 * (attempt + 1))
    if code != 0:
        raise RuntimeError(f"git fetch of {older['rev']}: {out}")

    def show(name):
        p = subprocess.run(["git", "show", f"{older['rev']}:{name}"], cwd=base, check=True,
                           stdout=subprocess.PIPE)
        return p.stdout

    files_ = {"lake-manifest.json": show("lake-manifest.json")}
    if older["toolchain"] == project["toolchain"]:
        return files_, {}
    return files_, {**files_, "lean-toolchain": show("lean-toolchain")}


class Case:
    def __init__(self, project, base, work, zan, rules):
        self.project, self.base, self.work = project, base, work
        self.zan, self.rules = zan, rules
        self.committed = manifest(base)
        self.watched = remotes(self.committed)

    def copy(self, side, start, hooks):
        # The name of the project directory is the same on each side.
        top = os.path.join(self.work, side)
        shutil.rmtree(top, ignore_errors=True)
        os.makedirs(top)
        into = os.path.join(top, "project")
        run(["cp", "-a", self.base, into])
        for name, data in start.items():
            with open(os.path.join(into, name), "wb") as f:
                f.write(data)
        if hooks == "added":
            with open(os.path.join(into, "lakefile.lean"), "ab") as f:
                f.write(HOOK)
        return into

    def once(self, names, start, hooks):
        env = {k: v for k, v in os.environ.items() if not k.startswith("LAKE")}
        env["MATHLIB_NO_CACHE_ON_UPDATE"] = "1"
        env["NO_COLOR"] = "1"
        env["ZAN_NO_PROGRESS"] = "1"
        flags = [] if hooks else ["--no-hooks"]
        plan = {
            "lake": ["lake", "update", *names],
            "compat": [self.zan, "update", "--lake-compat", *flags, *names],
            "plain": [self.zan, "update", *flags, *names],
        }
        before = refs(self.watched)
        got, runs = {}, {}
        for side, args in plan.items():
            into = self.copy(side, start, hooks)
            code, out, secs = run(args, cwd=into, env=env)
            out = out.replace(into, "PROJECT")
            runs[side] = {"exit": code, "seconds": secs, "output": out[-20000:]}
            got[side] = state(into)
            runs[side]["post_update"] = [
                n for n in got[side]["packages"]
                if b"post_update" in (read(os.path.join(
                    into, got[side]["parsed"].get("packagesDir") or ".lake/packages",
                    n, "lakefile.lean")) or b"")
            ]
        self.watched |= remotes(*(s["parsed"] for s in got.values()))
        after = refs(self.watched)
        moved = [k for k in before if before[k] != after[k]]
        unseen = [k for k in after if k not in before]
        flaky = [s for s in runs if runs[s]["exit"] != 0 and NETWORK.search(runs[s]["output"])]
        res = {"runs": runs, "moved": moved, "flaky": flaky, "refs": after, "unseen": unseen}
        res["packages"] = len(got["lake"]["packages"])
        res["toolchain"] = {s: text(got[s]["toolchain"]) for s in got}
        old = {n: start.get(n) or read(os.path.join(self.base, n))
               for n in ("lake-manifest.json", "lean-toolchain")}
        res["manifest_changed"] = got["lake"]["manifest"] != old["lake-manifest.json"]
        res["moved_packages"] = moves(old["lake-manifest.json"], got["lake"]["manifest"])
        res["toolchain_changed"] = got["lake"]["toolchain"] != old["lean-toolchain"]
        for side in ("compat", "plain"):
            diffs = compare(got["lake"], got[side])
            if side == "plain":
                diffs += message_differences(runs["lake"]["output"], runs[side]["output"])
            if (runs["lake"]["exit"] == 0) != (runs[side]["exit"] == 0):
                diffs.insert(0, difference("project", ".", "exit code",
                                           runs["lake"]["exit"], runs[side]["exit"]))
            for d in diffs:
                d["rule"] = name_it(d, side, hooks, self.rules)
            res[side] = {
                "delegated": DELEGATED in runs[side]["output"],
                "manifest_same": got["lake"]["manifest"] == got[side]["manifest"],
                "differences": diffs,
            }
        return res

    def repeat(self, label, names, state_name="committed", start=None, hooks=None):
        """Run the case, and again while upstream moves or the network fails."""
        tries = []
        for _ in range(TRIES):
            res = self.once(names, start or {}, hooks)
            again = [f"moved, the ref or the default branch: {k}" for k in res["moved"]] + [f"network: {s}" for s in res["flaky"]]
            again += [f"new remote: {k}" for k in res["unseen"]]
            if not again:
                break
            tries.append(again)
        res.pop("unseen")
        res.update(case=label, start=state_name, names=names, hooks=hooks, repeated=tries, settled=not again)
        return res


def main():
    corpus, name, zan, work, out = sys.argv[1:6]
    only = sys.argv[6:]
    here = os.path.dirname(os.path.abspath(__file__))
    with open(os.path.join(here, "rules.json"), encoding="utf-8") as f:
        rules = json.load(f)["rules"]
    with open(corpus, encoding="utf-8") as f:
        project = next(p for p in json.load(f) if p["name"] == name)
    base = os.path.join(work, "base")
    checkout(project["url"], project["rev"], base)
    c = Case(project, base, work, os.path.abspath(zan), rules)
    cases = [("all", [], "committed", {}, None)]
    for p in direct(c.committed):
        n = plain_name(p["name"])
        cases.append((n, [n], "committed", {}, None))
    if project.get("hooks"):
        cases.append((f"all, with hooks ({project['hooks']})", [], "committed", {}, project["hooks"]))
    older, older_toolchain = older_state(project, base)
    if older:
        c.watched |= remotes(json.loads(older["lake-manifest.json"]))
        cases.append(("older, all", [], "older", older, None))
        rev = {p["name"]: p.get("rev") for p in json.loads(older["lake-manifest.json"])["packages"]}
        for p in direct(c.committed):
            if p.get("rev") != rev.get(p["name"]):
                n = plain_name(p["name"])
                cases.append((f"older, {n}", [n], "older", older, None))
    if older_toolchain:
        cases.append(("older toolchain, all", [], "older toolchain", older_toolchain, None))
    done = []
    for label, names, state_name, start, hooks in cases:
        if only and label not in only:
            continue
        res = c.repeat(label, names, state_name, start, hooks)
        done.append(res)
        open_diffs = [d for d in res["plain"]["differences"] if d["rule"] is None]
        print(f"{name}, {label}: {res['moved_packages']} packages move, lake exit {res['runs']['lake']['exit']}, "
              f"compat manifest {'same' if res['compat']['manifest_same'] else 'DIFFERENT'}, "
              f"plain has {len(open_diffs)} differences with no name, "
              f"seconds {[r['seconds'] for r in res['runs'].values()]}, "
              f"repeated {res['repeated']}", flush=True)
        # Save after each case, so that a stopped job keeps its results.
        with open(out, "w", encoding="utf-8") as f:
            json.dump({"project": project, "cases": done, "expected": len(cases)}, f, indent=1)
    for side in ("lake", "compat", "plain"):
        shutil.rmtree(os.path.join(work, side), ignore_errors=True)


if __name__ == "__main__":
    main()
