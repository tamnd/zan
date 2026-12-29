"""Build a public Lean project with Lake and with zan, and compare.

Usage: python -I check.py ZAN PROJECT WORK OUT [--rev COMMIT] [--minutes N]

PROJECT is a GitHub repository, for example `teorth/pfr`. The script takes
the newest commit of the default branch, or COMMIT. WORK is an empty
directory, and OUT gets `result.json` and the logs.

Each build runs at the same path, WORK/case, from a new copy of the clone:

1. Lake: `lake exe cache get` when the project uses Mathlib, then
   `lake build`, and `lake test` when the project has a test driver. This is
   the `lake` of the toolchain, with no zan.
2. zan: `zan sync`, `zan build` and `zan test`, with no other options. If the
   tests take Lake more than an hour, zan does not run them, because a job on
   GitHub has only six hours.
3. The engine of zan, when it knows the toolchain: the packages stay, the
   build files of the project go away, and `zan build --engine native` runs.

For each side of zan, the script compares with Lake:

- the exit code of the build and of the tests, and the targets that failed,
- each file in `.lake/build` of the project, byte for byte, and each file
  that both have in `.lake/build` of a package. Lake compiles a few modules
  of Batteries for the program that gets the cache, and zan has them from the
  cache. The trace in the cache has no list of inputs, so for these the
  hashes in the traces must be equal. A few `.hash` files in the cache have
  no zeros at the start of the hash. Lake cannot read them, and it writes them
  again when a build or a test needs the module, so these zeros do not count.
  A package can also have an archive with its build files. Lake can unpack it
  while a target of the package writes the same trace, so a trace can be the
  one of the archive on one side only,
- the targets that the build compiled: zan must not compile one that Lake
  did not compile, such as a module of Mathlib,
- the files of the project that Git knows: a build must not change them in
  another way than Lake does.

After the build of zan, `lake build --no-build` must find nothing to do, if
Lake finds nothing to do after its own build. A second `zan build` must not
change a file.

Some projects do not give the same files each time, also with only Lake. So
when a file differs, Lake builds the project once more, and its packages too
if the file is of a package. If files of a few modules still differ, Lake
builds only these modules some more times. A file that also differs between
two builds of Lake does not count. OUT gets the traces of packages that
differ.

The engine of zan runs without the object cache of zan, so that it compiles
each C file. The cache has its own check, object-cache.yml.

The result is one of these:

- `same`: no difference.
- `both fail`: Lake cannot build the commit, and zan fails in the same way.
- `skipped`: the project is too old or too large for this check, or a
  server did not answer.
- `different`: the exit code is 1.
"""

import argparse
import hashlib
import json
import os
import pathlib
import re
import shutil
import signal
import subprocess
import sys
import tarfile
import tempfile
import time
import zlib

# zan gives its own answers from this Lean version.
OLDEST = 30
ENGINE = ("v4.35.0", "v4.36.0", "v4.37.0", "v4.37.1", "v4.38.0-rc2")
REFUSED = "Z0201"
FALLBACK = "Lake does the build, not the engine of zan: "
BUILT = re.compile(r"^\S+ (?:\[\d+/\d+\] )?(?:\(Optional\) )?(?:Built|Building) (\S+)", re.MULTILINE)
FAILED = re.compile(r"^- (\S+)$", re.MULTILINE)
SHOWN = 40
# How often Lake builds a module again whose files differ, and for how many.
ROUNDS = 8
MODULES = 5
# Tests that take Lake longer than this, in seconds, do not run with zan.
LONG_TESTS = 3600
MODULE_FILE = re.compile(r"\./(?:lib/lean|ir)/([\w/]+)\.[a-z.]+")


class Skip(Exception):
    """The check cannot say anything about this project."""


def trace_facts(file):
    """The `depHash` of a trace, and if the trace lists its inputs."""
    try:
        trace = json.loads(file.read_bytes())
    except ValueError:
        return None, True
    if not isinstance(trace, dict):
        return None, True
    return trace.get("depHash"), bool(trace.get("inputs"))


def digest_of(file):
    with open(file, "rb") as data:
        return hashlib.file_digest(data, "blake2b").hexdigest()[:32]


def full_hash(file):
    """The text of a `.hash` file, with the zeros at its start."""
    return file.read_text(errors="replace").rjust(16, "0")


def same(one, two):
    """If two files are the same. One trace of a package can come from a
    cache, and the other from a build."""
    if one == two:
        return True
    if not (isinstance(one, tuple) and isinstance(two, tuple)):
        return False
    return one[1] is not None and one[1] == two[1] and one[2] != two[2]


class Check:
    def __init__(self, args):
        self.zan = pathlib.Path(args.zan).resolve()
        self.project = args.project
        self.rev = args.rev
        self.limit = args.minutes * 60
        self.work = pathlib.Path(args.work).resolve()
        self.out = pathlib.Path(args.out).resolve()
        self.start, self.case = self.work / "start", self.work / "case"
        self.faults = []
        self.texts = {}
        self.result = {"project": self.project}

    # The three sides.

    def run(self):
        self.work.mkdir(parents=True, exist_ok=True)
        self.out.mkdir(parents=True, exist_ok=True)
        try:
            self.clone()
            lake = self.lake_side()
            zan = self.zan_side(lake)
            try:
                engine = self.engine_side(zan)
            finally:
                # After the engine, because this can build the project again.
                self.compare("zan build", "zan", lake, zan)
            if engine:
                self.compare("the engine", "engine", lake, engine)
            self.result["result"] = "different" if self.faults else "same" if lake["build"] == 0 else "both fail"
        except Skip as e:
            self.result["result"] = "skipped"
            self.result["why"] = str(e)
        self.result["faults"] = self.faults
        (self.out / "result.json").write_text(json.dumps(self.result, indent=1) + "\n")
        print(json.dumps(self.result, indent=1))
        return 1 if self.faults else 0

    def clone(self):
        url = f"https://github.com/{self.project}"
        self.start.mkdir()
        self.need(["git", "init", "-q"], self.start)
        self.need(["git", "remote", "add", "origin", url], self.start)
        self.need(["git", "fetch", "-q", "--depth", "1", "origin", self.rev or "HEAD"], self.start)
        self.need(["git", "checkout", "-q", "--detach", "FETCH_HEAD"], self.start)
        self.result["commit"] = self.need(["git", "rev-parse", "HEAD"], self.start).strip()
        try:
            toolchain = (self.start / "lean-toolchain").read_text().strip()
        except OSError:
            raise Skip("the project has no lean-toolchain") from None
        self.toolchain = toolchain
        self.tag = toolchain.rpartition(":")[2]
        self.result["lean"] = self.tag
        found = re.fullmatch(r"v4\.(\d+)\.\d+(-rc\d+)?", self.tag)
        if not found or int(found[1]) < OLDEST:
            raise Skip(f"zan has no answers of its own for Lean {self.tag}")
        manifest = self.start / "lake-manifest.json"
        if not manifest.is_file():
            raise Skip("the project has no lake-manifest.json")
        self.packages = [p["name"] for p in json.loads(manifest.read_text()).get("packages", [])]
        self.mathlib = "mathlib" in self.packages
        self.result["mathlib"] = self.mathlib
        self.need([self.zan, "toolchain", "install", toolchain], self.start)
        self.lake = pathlib.Path(self.need([self.zan, "toolchain", "which", "lake"], self.start).strip())

    def lake_build(self, name):
        """Build a new copy of the project with Lake."""
        self.fresh()
        env = self.lake_env()
        first = set()
        if self.mathlib:
            for tries in range(3):
                code, log = self.call(name, [self.lake, "exe", "cache", "get"], env)
                # Lake compiles the program that gets the files.
                first |= set(BUILT.findall(log))
                if code == 0:
                    break
                time.sleep(30 * (tries + 1))
            else:
                raise Skip("`lake exe cache get` failed three times")
        side = self.build(name, [self.lake, "build"], env)
        if side["build"] != 0:
            # Lake can fail because a server did not answer.
            again = self.build(name, [self.lake, "build"], env)
            again["built"] |= side["built"]
            side = again
        side["built"] |= first
        return side

    def lake_side(self):
        side = self.lake_build("lake")
        env = self.lake_env()
        side["no-build"] = self.no_build()
        side["test"] = None
        if self.call("lake", [self.lake, "check-test"], env)[0] == 0:
            before = self.changed()
            began = time.monotonic()
            side["test"], _ = self.call("lake", [self.lake, "test"], env)
            self.result["long tests"] = time.monotonic() - began > LONG_TESTS
        # Tests can change files of the project.
        side["git"] = before if self.result.get("long tests") else self.changed()
        # Only the files of the project stay, for the diff of a trace.
        self.keep("lake")
        # The next side gets its files of Mathlib from the network.
        shutil.rmtree(self.work / "mathlib-cache", ignore_errors=True)
        self.result.update({"lake-build": side["build"], "lake-test": side["test"], "files": len(side["files"])})
        return side

    def zan_side(self, lake):
        self.fresh()
        env = self.zan_env()
        for tries in range(3):
            code, log = self.call("zan", [self.zan, "sync"], env)
            if code == 0:
                break
            time.sleep(30 * (tries + 1))
        else:
            self.faults.append(f"`zan sync` failed with {code}: {log[-600:]}")
        command = [self.zan, "build"]
        side = self.build("zan", command, env)
        if REFUSED in side["log"]:
            # By design: zan asks before Lake compiles a library that should
            # come from a cache.
            self.result["asked"] = True
            command.append("--allow-build=all")
            side = self.build("zan", command, env)
        elif side["build"] != 0 and lake["build"] == 0:
            side = self.build("zan", command, env)
        side["no-build"] = self.no_build()
        before = self.digests()
        code, _ = self.call("zan", command, env)
        if code != side["build"]:
            self.faults.append(f"the second `zan build` ended with {code}, not {side['build']}")
        if side["build"] == 0 and self.digests() != before:
            self.faults.append("the second `zan build` changed files")
        side["test"] = None
        if self.result.get("long tests"):
            # Nothing to compare: the summary says so.
            side["test"] = lake["test"]
        elif lake["test"] is not None:
            side["test"], _ = self.call("zan", [self.zan, "test", *command[2:]], env)
        side["git"] = self.changed()
        self.keep("zan")
        return side

    def engine_side(self, zan):
        if self.tag not in ENGINE:
            self.result["engine"] = "does not know this Lean version"
            return None
        shutil.rmtree(self.case / ".lake" / "build", ignore_errors=True)
        command = [self.zan, "build", "--engine", "native"]
        if self.result.get("asked"):
            command.append("--allow-build=all")
        side = self.build("engine", command, self.zan_env() | {"ZAN_OBJECT_CACHE": "0"})
        why = next((x.split(FALLBACK, 1)[1] for x in side["log"].splitlines() if FALLBACK in x), None)
        self.result["engine"] = f"Lake did the build: {why}" if why else "built"
        side["no-build"] = self.no_build()
        # The tests and the clones are those of the side before.
        side["test"], side["git"] = zan["test"], zan["git"]
        self.keep("engine")
        return side

    # The comparison.

    def compare(self, who, name, lake, zan):
        for key, what in (("build", "the build"), ("test", "the tests"), ("no-build", "`lake build --no-build`")):
            if lake[key] != zan[key]:
                self.faults.append(f"{who}: {what} ended with {zan[key]}, and with {lake[key]} for Lake")
        if lake["failed"] != zan["failed"]:
            self.faults.append(f"{who}: other targets failed: {sorted(lake['failed'] ^ zan['failed'])[:SHOWN]}")
        if lake["git"] != zan["git"]:
            self.faults.append(f"{who}: other files of the project changed: {zan['git'][:SHOWN]}, not {lake['git'][:SHOWN]}")
        more = sorted(zan["built"] - lake["built"])
        if more:
            self.faults.append(f"{who}: compiled {len(more)} targets that Lake did not compile: {more[:SHOWN]}")
        one, two = lake["files"], zan["files"]
        own = {f for f in one.keys() | two.keys() if f.startswith("./")}
        differ = {f for f in own if one.get(f) != two.get(f)}
        differ |= {f for f in one.keys() & two.keys() if not same(one[f], two[f])}
        if lake["build"] != 0:
            # Lake stops at the first error, so what is there differs.
            differ = {f for f in differ if f in one and f in two}
        if differ:
            differ -= self.unpacked(one, two, differ)
        if differ:
            differ -= self.unstable(lake, any(not f.startswith("./") for f in differ))
            differ -= self.repeat(lake, differ)
        if differ:
            for side, files in (("lake", lake), (name, zan)):
                self.keep_texts(side, files, differ)
            shown = {f: "only Lake" if f not in two else "only zan" if f not in one else "other bytes" for f in sorted(differ)[:SHOWN]}
            self.faults.append(f"{who}: {len(differ)} files differ: {json.dumps(shown)}")
        missing = {f for f in one.keys() - two.keys() if not f.startswith("./")}
        extra = {f for f in two.keys() - one.keys() if not f.startswith("./")}
        self.result.setdefault("packages", {})[who] = {
            "only Lake": len(missing), "only zan": len(extra),
            "examples": sorted(missing)[:5] + sorted(extra)[:5],
        }

    def unpacked(self, one, two, files):
        """The traces in `files` that are the same but for the text in them,
        and that one side has from the archive of the package."""
        found = set()
        for name in sorted({f.partition("/")[0] for f in files} - {"."}):
            folder = self.case / ".lake" / "packages" / name / ".lake"
            for archive in sorted([*folder.glob("*.tar.gz"), *folder.glob("*.barrel")]):
                with tempfile.TemporaryDirectory(dir=self.work) as root, tarfile.open(archive) as tar:
                    tar.extractall(root, filter="data")
                    inside = self.folder(f"{name}/", pathlib.Path(root))
                for f in files & inside.keys():
                    a, b = one.get(f), two.get(f)
                    if isinstance(a, tuple) and isinstance(b, tuple) and a[1:] == b[1:] and inside[f] in (a, b):
                        found.add(f)
        if found:
            self.result["from an archive"] = sorted({*self.result.get("from an archive", []), *found})[:SHOWN]
        return found

    def unstable(self, lake, packages):
        """The files that two builds of Lake from the same source do not make
        the same. With `packages`, build the packages again too."""
        kind = "all twice" if packages else "twice"
        if kind not in lake:
            if packages:
                again = self.lake_build("lake-again")
            else:
                shutil.rmtree(self.case / ".lake" / "build", ignore_errors=True)
                again = self.build("lake-again", [self.lake, "build"], self.lake_env())
            one, two = lake["files"], again["files"]
            own = {f for f in one.keys() | two.keys() if f.startswith("./") and one.get(f) != two.get(f)}
            others = {f for f in one.keys() & two.keys() if packages and not same(one[f], two[f])}
            lake[kind] = own | others
            self.keep_texts("lake", lake, others)
            self.keep_texts("lake-again", again, others)
            self.result["unstable"] = sorted(lake[kind])[:SHOWN]
        return lake[kind]

    def repeat(self, lake, files):
        """The files of modules in `files` that Lake does not make the same
        when it builds only these modules again."""
        modules = {f: m[1] for f in files if (m := MODULE_FILE.fullmatch(f)) and f in lake["files"]}
        names = sorted(set(modules.values()))
        if not 1 <= len(names) <= MODULES:
            return set()
        root = self.case / ".lake" / "build"
        seen = {f: {lake["files"][f]} for f in modules}
        for _ in range(ROUNDS):
            for name in names:
                for folder in ("lib/lean", "ir"):
                    for old in (root / folder / name).parent.glob(pathlib.PurePath(name).name + ".*"):
                        old.unlink()
            targets = ["+" + name.replace("/", ".") for name in names]
            if self.call("lake-again", [self.lake, "build", *targets], self.lake_env())[0] != 0:
                break
            for file, digests in seen.items():
                if (root / file).is_file():
                    digests.add(digest_of(root / file))
            if all(len(digests) > 1 for digests in seen.values()):
                break
        found = {f for f, digests in seen.items() if len(digests) > 1}
        self.result["unstable"] = sorted({*self.result.get("unstable", []), *found})[:SHOWN]
        return found

    # Commands and files.

    def lake_env(self):
        env = {k: v for k, v in os.environ.items() if not k.startswith("ZAN_")}
        env["PATH"] = f"{self.lake.parent}{os.pathsep}{env['PATH']}"
        env["ELAN_TOOLCHAIN"] = self.toolchain
        env["MATHLIB_CACHE_DIR"] = str(self.work / "mathlib-cache")
        return env

    def zan_env(self):
        """`lake` and `lean` are zan, as on the computer of a user."""
        folder = self.work / "bin"
        if not folder.is_dir():
            folder.mkdir()
            for name in ("zan", "lake", "lean", "leanc", "elan"):
                (folder / name).symlink_to(self.zan)
        env = dict(os.environ)
        env["PATH"] = f"{folder}{os.pathsep}{env['PATH']}"
        return env

    def need(self, args, cwd):
        """Run a command that must work, else the check stops."""
        for tries in range(3):
            done = subprocess.run([str(a) for a in args], cwd=cwd, check=False, capture_output=True, text=True)
            if done.returncode == 0:
                return done.stdout
            time.sleep(20 * (tries + 1))
        raise Skip(f"{' '.join(map(str, args))} failed: {done.stderr[-600:]}")

    def call(self, name, args, env):
        """Run a command in the project. Its output goes to the log `name`."""
        log = self.out / f"{name}.log"
        with open(log, "ab") as file:
            file.write(f"\n$ {' '.join(map(str, args))}\n".encode())
            file.flush()
            size = file.tell()
            # A group of its own, so that all processes stop at the limit.
            child = subprocess.Popen(
                [str(a) for a in args], cwd=self.case, env=env, stdin=subprocess.DEVNULL,
                stdout=file, stderr=subprocess.STDOUT, start_new_session=True,
            )
            began = time.monotonic()
            try:
                code = child.wait(timeout=self.limit)
            except subprocess.TimeoutExpired:
                os.killpg(child.pid, signal.SIGKILL)
                child.wait()
                raise Skip(f"`{' '.join(map(str, args))}` took more than {self.limit // 60} minutes") from None
        with open(log, "rb") as file:
            file.seek(size)
            text = file.read().decode(errors="replace")
        print(f"{name}: {' '.join(map(str, args[1:]))}: exit code {code}, {time.monotonic() - began:.0f} s", flush=True)
        return code, text

    def build(self, name, args, env):
        code, log = self.call(name, args, env)
        self.texts = {}
        files, texts = self.digests(), self.texts
        self.texts = {}
        tail = log.rpartition("Some required targets logged failures:")[2] if code else ""
        return {
            "build": code, "log": log, "failed": set(FAILED.findall(tail)), "built": set(BUILT.findall(log)),
            "files": files, "texts": texts,
        }

    def no_build(self):
        return self.call("no-build", [self.lake, "build", "--no-build"], self.lake_env())[0]

    def fresh(self):
        shutil.rmtree(self.case, ignore_errors=True)
        shutil.copytree(self.start, self.case, symlinks=True)

    def changed(self):
        """What `git status` says of the project, with the bytes of the files."""
        done = subprocess.run(["git", "status", "--porcelain", "-z"], cwd=self.case, check=True, capture_output=True, text=True)
        found = []
        for entry in filter(None, done.stdout.split("\0")):
            file = self.case / entry[3:]
            digest = hashlib.sha256(file.read_bytes()).hexdigest()[:16] if file.is_file() else "-"
            found.append(f"{entry} {digest}")
        return sorted(found)

    def digests(self):
        """The hash of each build file of the project and of its packages. For
        a trace of a package, also its `depHash`, and if it lists inputs. For
        a `.hash` file of a package, the hash in it."""
        roots = {"./": self.case / ".lake" / "build"}
        for name in self.packages:
            roots[f"{name}/"] = self.case / ".lake" / "packages" / name / ".lake" / "build"
        found = {}
        for start, root in roots.items():
            found |= self.folder(start, root)
        return found

    def folder(self, start, root):
        """The same for one folder. `start` is the name of its package."""
        found = {}
        for folder, _, files in os.walk(root):
            for file in files:
                full = pathlib.Path(folder) / file
                if not full.is_file():
                    continue
                name = start + full.relative_to(root).as_posix()
                if start != "./" and file.endswith(".hash"):
                    found[name] = full_hash(full)
                    continue
                digest = digest_of(full)
                if start != "./" and file.endswith(".trace"):
                    digest = (digest, *trace_facts(full))
                    # To show a difference.
                    self.texts[name] = zlib.compress(full.read_bytes())
                found[name] = digest
        return found

    def keep(self, name):
        """Copy the small text files of the build of the project to OUT."""
        root = self.case / ".lake" / "build"
        for file in root.rglob("*.trace"):
            target = self.out / "traces" / name / file.relative_to(root)
            target.parent.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(file, target)

    def keep_texts(self, name, side, files):
        """Copy the traces of packages in `files` to OUT."""
        for file in sorted(files)[:SHOWN]:
            if file in side["texts"]:
                target = self.out / "differ" / name / file
                target.parent.mkdir(parents=True, exist_ok=True)
                target.write_bytes(zlib.decompress(side["texts"][file]))


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("zan")
    parser.add_argument("project")
    parser.add_argument("work")
    parser.add_argument("out")
    parser.add_argument("--rev", default="")
    parser.add_argument("--minutes", type=int, default=90, help="the limit for one command")
    sys.exit(Check(parser.parse_args()).run())


if __name__ == "__main__":
    main()
