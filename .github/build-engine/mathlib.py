"""Build a part of Mathlib with Lake and with `zan build --engine native`,
and compare each file that the two wrote.

Usage: python -I mathlib.py ZAN TAG SHARD SHARDS WORK OUT [--limit N]
       [--mem SIZE]

The script clones Mathlib at TAG and gets its build files from the cache. It
splits the modules of the library `Mathlib` into SHARDS parts with a hash of
the name, and takes part SHARD (from 1). All parts together are all modules.
`--limit` takes only the first N modules of the part.

For the modules of the part, and with the files of all other modules from
the cache:

1. `lake build --no-build` must find everything up to date.
2. The files of the part are moved away, and Lake builds its modules.
3. The same with zan. In parts with an even number, zan goes first.
4. Each file of Lake and of zan must have the same bytes: `.olean`,
   `.ilean`, `.c`, `.trace`, `.hash` and the others.
5. A module that differs is built once more. When two builds of Lake from
   the same files also differ, the output of Lean is not the same each time,
   and the module is "unstable". A module that imports an unstable one is
   built again with zan from the files that Lake built.
6. With the files of zan in place, `lake build --no-build` must accept them.

No build may change a file of another module. The engine must do the build:
the script fails when zan gives it to Lake.

The script measures the time of both builds, and once a second the memory of
all their processes. `--mem` goes to zan. zan never stops a process to get its
memory, so a module that needs more than zan expected can go over the limit.
That is only a number in the report. The script fails when zan started a
process that did not fit.

It also compares the files of Lake with the ones from the cache,
which another computer built. That is only a number in the report.
"""

import argparse
import hashlib
import json
import os
import pathlib
import re
import shutil
import sys
import threading
import time

HERE = pathlib.Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))

import real  # noqa: E402

ROUNDS = 8
LAKE_TRIES = 4
MIB = 1024 * 1024


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("zan")
    parser.add_argument("tag", choices=["v4.35.0", "v4.36.0", "v4.37.0", "v4.37.1", "v4.38.0-rc2"])
    parser.add_argument("shard", type=int)
    parser.add_argument("shards", type=int)
    parser.add_argument("work")
    parser.add_argument("out")
    parser.add_argument("--limit", type=int, default=0)
    parser.add_argument("--mem", default="")
    args = parser.parse_args()
    out = pathlib.Path(args.out).resolve()
    out.mkdir(parents=True, exist_ok=True)
    part = Part(args, pathlib.Path(args.zan).resolve(), pathlib.Path(args.work).resolve(), out)
    result = {"tag": args.tag, "shard": args.shard, "shards": args.shards, "faults": []}
    try:
        part.compare(result)
    except real.Failure as e:
        result["faults"].append(str(e))
    (out / "result.json").write_text(json.dumps(result, indent=1) + "\n")
    print(json.dumps({k: v for k, v in result.items() if k != "names"}, indent=1))
    if result["faults"]:
        sys.exit(f"{len(result['faults'])} faults")


class Memory(threading.Thread):
    """Looks each second at the memory of all processes of the build. A page
    that n processes share counts as 1/n in each of them (`Pss`), so the sum
    counts it one time.

    The processes are read one after the other. When one starts or ends in
    between, the parts of the others change and the sum is wrong. So a look
    counts only when a second one right after it gives the same."""

    TRIES = 6

    def __init__(self):
        super().__init__(daemon=True)
        self.peak = 0
        # For each look: the processes, the private memory of all, the files
        # of all (each page one time), the files of the largest one, and
        # the private memory that these processes had when the last one of
        # them started.
        self.looks = []
        # The seconds in which no two looks gave the same.
        self.unsteady = 0
        self.stop = threading.Event()

    def run(self):
        at_start = {}
        while not self.stop.wait(1.0):
            before = self.look()
            for _ in range(self.TRIES):
                now = self.look()
                if self.same(before, now):
                    break
                before = now
            else:
                self.unsteady += 1
                continue
            _, private, files, largest = now
            if now[0].keys() - at_start.keys():
                at_start = now[0]
            known = sum(at_start[pid] for pid in now[0])
            self.looks.append((len(now[0]), private // 1024, files // 1024, largest // 1024, known // 1024))
            self.peak = max(self.peak, (private + files) * 1024)

    @staticmethod
    def same(one, two):
        """The same processes, and sums that are at most 1% apart."""
        a, b = one[1] + one[2], two[1] + two[2]
        return one[0].keys() == two[0].keys() and abs(a - b) * 100 <= max(a, b)

    @staticmethod
    def look():
        """In KiB: the private memory of each process, the sum of it, the
        files, and the files of the largest process."""
        pids, private, files, largest = {}, 0, 0, 0
        for pid in filter(str.isdigit, os.listdir("/proc")):
            try:
                name = pathlib.Path(f"/proc/{pid}/comm").read_text().strip()
                if name in ("lean", "clang", "ld.lld"):
                    text = pathlib.Path(f"/proc/{pid}/smaps_rollup").read_text()
                    kib = {m[1]: int(m[2]) for m in re.finditer(r"^(\w+): +(\d+) kB", text, re.M)}
                    parts = kib["Pss_Anon"] + kib["Pss_Shmem"], kib["Pss_File"]
                    pids[pid] = parts[0]
                    private += parts[0]
                    files += parts[1]
                    largest = max(largest, kib["Rss"] - kib["Anonymous"])
            except (OSError, KeyError):
                # The process ended.
                pass
        return pids, private, files, largest

    def end(self):
        self.stop.set()
        self.join()


def too_much(looks, limit):
    """The looks with more MiB than `limit`, and those of them that zan could
    avoid. It cannot avoid one when a process runs alone, or when all fits
    without the memory that the processes took after the last start."""
    over = [x for x in looks if x[1] + x[2] > limit]
    return over, [x for x in over if x[0] > 1 and min(x[1], x[4]) + x[2] > limit]


def size(text):
    """The bytes of a size such as `2GiB` or `500MiB`."""
    found = re.fullmatch(r"([0-9]+)(MiB|GiB)", text)
    if not found:
        sys.exit(f"--mem needs a size such as 2GiB, not {text}")
    return int(found[1]) * (MIB if found[2] == "MiB" else 1024 * MIB)


class Part:
    """The modules of one part, in a clone of Mathlib."""

    def __init__(self, args, zan, work, out):
        self.zan, self.tag, self.out = zan, args.tag, out
        self.zan_first = args.shard % 2 == 0
        self.mem = ["--mem", args.mem] if args.mem else []
        self.peak, self.looks = 0, []
        self.root = work / "mathlib"
        self.saved = work / "saved"
        self.saved.mkdir(parents=True)
        real.run(["git", "clone", "-q", "--depth", "1", "--branch", self.tag,
                  "https://github.com/leanprover-community/mathlib4", self.root])
        if (self.root / "lean-toolchain").read_text().strip() != f"leanprover/lean4:{self.tag}":
            sys.exit(f"Mathlib {self.tag} has another toolchain")
        done = real.run([zan, "cache", "get"], cwd=self.root)
        if "the cache server does not have" in done.stdout + done.stderr:
            sys.exit(f"the cache of Mathlib {self.tag} is not complete")
        self.lake = real.run([zan, "toolchain", "which", "lake"], cwd=self.root).stdout.strip()
        # `Mathlib.lean` imports all modules of the library.
        text = real.read(self.root / "Mathlib.lean")
        names = sorted({m[2] for m in real.IMPORT.findall(text) if m[2].startswith("Mathlib.")} | {"Mathlib"})
        self.all = len(names)
        self.names = [
            n for n in names
            if int.from_bytes(hashlib.blake2b(n.encode(), digest_size=8).digest(), "big") % args.shards
            == args.shard - 1
        ]
        if args.limit:
            self.names = self.names[: args.limit]
        self.bases = {self.base(n) for n in self.names}

    @staticmethod
    def base(name):
        return name.replace(".", "/")

    def files(self, name):
        """The build files of a module, relative to `.lake/build`."""
        build = self.root / ".lake" / "build"
        found = []
        for top in ("lib/lean", "ir"):
            stem = build / top / self.base(name)
            if stem.parent.is_dir():
                found += [
                    f"{top}/{pathlib.PurePosixPath(self.base(name)).parent.as_posix()}/{entry.name}"
                    for entry in os.scandir(stem.parent)
                    if entry.is_file() and entry.name.split(".", 1)[0] == stem.name
                ]
        return sorted(found)

    def take(self, names, side):
        """Move the files of the modules to `saved/side`."""
        build, dest = self.root / ".lake" / "build", self.saved / side
        for name in names:
            for file in self.files(name):
                target = dest / file
                target.parent.mkdir(parents=True, exist_ok=True)
                os.rename(build / file, target)

    def put(self, names, side):
        """Copy the files of the modules from `saved/side` to the tree."""
        build, src = self.root / ".lake" / "build", self.saved / side
        for name in names:
            for file in self.files(name):
                (build / file).unlink()
            for file in self.kept(name, side):
                (build / file).parent.mkdir(parents=True, exist_ok=True)
                shutil.copy2(src / file, build / file)

    def kept(self, name, side):
        root, stem = self.saved / side, pathlib.PurePosixPath(self.base(name))
        found = []
        for top in ("lib/lean", "ir"):
            folder = root / top / stem.parent
            if folder.is_dir():
                found += [
                    f"{top}/{stem.parent.as_posix()}/{entry.name}"
                    for entry in os.scandir(folder)
                    if entry.is_file() and entry.name.split(".", 1)[0] == stem.name
                ]
        return sorted(found)

    def differing(self, name, one, two):
        """The files of the module that are not the same on both sides."""
        first, second = self.kept(name, one), self.kept(name, two)
        both = set(first) & set(second)
        return sorted(
            (set(first) ^ set(second))
            | {f for f in both if (self.saved / one / f).read_bytes() != (self.saved / two / f).read_bytes()}
        )

    def others(self):
        """The size and time of each build file of all other modules."""
        found = {}
        packages = self.root / ".lake" / "packages"
        for build in [self.root / ".lake" / "build", *sorted(packages.glob("*/.lake/build"))]:
            own = build.parent.parent == self.root
            for folder, _, files in os.walk(build):
                for file in files:
                    full = pathlib.Path(folder) / file
                    if own:
                        inner = full.relative_to(build).as_posix()
                        inner = inner.removeprefix("lib/lean/").removeprefix("ir/")
                        head, _, tail = inner.rpartition("/")
                        key = f"{head}/{tail.split('.', 1)[0]}".lstrip("/")
                        if key in self.bases:
                            continue
                    st = full.stat()
                    found[str(full.relative_to(self.root))] = (st.st_size, st.st_mtime_ns)
        return found

    def build(self, names, use_zan):
        """Build the modules, and give the seconds that it took."""
        who = "zan" if use_zan else "Lake"
        if use_zan:
            command, env = [self.zan, "build", *self.mem, *names], real.zan_env(self.tag)
        else:
            command, env = [self.lake, "build", *names], real.lake_env(self.tag)
        memory = Memory()
        memory.start()
        start = time.monotonic()
        done = real.run(command, cwd=self.root, env=env, check=False, timeout=4 * 3600)
        seconds = time.monotonic() - start
        memory.end()
        self.peak, self.looks = memory.peak, memory.looks
        with open(self.out / "memory.jsonl", "a", encoding="utf-8") as file:
            file.write(json.dumps({"who": who, "modules": len(names), "unsteady": memory.unsteady, "MiB": memory.looks}) + "\n")
        log = done.stdout + done.stderr
        with open(self.out / f"{who}.log", "a", encoding="utf-8") as file:
            file.write(log)
        if done.returncode != 0:
            raise real.Failure(f"the build of {who} failed with {done.returncode}:\n{log[-4000:]}")
        if use_zan:
            why = next((x.split(real.FALLBACK, 1)[1] for x in log.splitlines() if real.FALLBACK in x), None)
            if why is not None:
                raise real.Failure(f"zan gave the build to Lake: {why}")
            built = real.counts(log)
            if built is None or built[0] != len(names):
                raise real.Failure(f"zan built {built}, not {len(names)} modules:\n{log[-2000:]}")
        print(f"{who} built {len(names)} modules in {seconds:.0f} s", flush=True)
        return round(seconds)

    def accepted(self, when):
        """Lake must find nothing to build."""
        done = real.run([self.lake, "build", "--no-build", *self.names], cwd=self.root,
                        env=real.lake_env(self.tag), check=False)
        if done.returncode != 0:
            raise real.Failure(f"{when}, Lake wants to build:\n{(done.stdout + done.stderr)[-4000:]}")

    def below(self, name):
        """All modules of Mathlib that the module imports, also through others."""
        seen, todo = set(), [name]
        while todo:
            text = real.read(self.root / f"{self.base(todo.pop())}.lean")
            for found in real.IMPORT.findall(text):
                if found[2].startswith("Mathlib.") and found[2] not in seen:
                    seen.add(found[2])
                    todo.append(found[2])
        return seen

    def compare(self, result):
        names = self.names
        result.update({"all": self.all, "modules": len(names)})
        self.accepted("with the files of the cache")
        self.take(names, "cache")
        others = self.others()
        seconds, peak, looks = {}, {}, {}
        for use_zan in (self.zan_first, not self.zan_first):
            side = "zan" if use_zan else "lake"
            seconds[side] = self.build(names, use_zan)
            peak[side], looks[side] = self.peak // MIB, self.looks
            if self.others() != others:
                raise real.Failure(f"{side} changed files of other modules")
            self.take(names, side)
        result["seconds"] = seconds
        result["peak MiB"] = peak
        if self.mem:
            result["limit MiB"] = size(self.mem[1]) // MIB
            result["over the limit"] = {}
            for side in looks:
                over, avoidable = too_much(looks[side], result["limit MiB"])
                result["over the limit"][side] = len(over)
                if side == "zan" and avoidable:
                    most = max(x[1] + x[2] for x in avoidable)
                    result["faults"].append(f"zan started a process that did not fit: {most} MiB, --mem {self.mem[1]}")
        result["files"] = sum(len(self.kept(n, "lake")) for n in names)
        if any(not self.kept(n, "lake") for n in names):
            raise real.Failure("Lake wrote no files for a module")

        differ = {n: d for n in names if (d := self.differing(n, "lake", "zan"))}
        result["first"] = {n: d for n, d in sorted(differ.items())}
        self.put(names, "lake")
        unstable = {}
        for step in range(ROUNDS):
            if not differ:
                break
            print(f"round {step}: {len(differ)} modules differ: {sorted(differ)[:20]}", flush=True)
            roots = sorted(n for n in differ if not (self.below(n) & set(differ)))
            for name, files in self.again(roots, differ, step).items():
                unstable[name] = files
            for name in roots:
                left = sorted(set(differ[name]) - set(unstable.get(name, ())))
                if left:
                    result["faults"].append(f"{name}: only the files of zan differ: {left}")
                    self.show(name, left, "zan" if step == 0 else f"zan{step - 1}")
            rest = sorted(set(differ) - set(roots))
            differ = {}
            if rest:
                self.clear(rest)
                self.build(rest, use_zan=True)
                self.take(rest, f"zan{step}")
                self.put(rest, "lake")
                differ = {n: d for n in rest if (d := self.differing(n, "lake", f"zan{step}"))}
        if differ:
            result["faults"].append(f"{len(differ)} modules still differ: {sorted(differ)[:20]}")
        result["unstable"] = {n: sorted(f) for n, f in sorted(unstable.items())}

        self.put(names, "zan")
        self.accepted("with the files of zan")
        result["cache"] = self.with_cache(names)

    def clear(self, names):
        build = self.root / ".lake" / "build"
        for name in names:
            for file in self.files(name):
                (build / file).unlink()

    def again(self, roots, differ, step):
        """Build the modules with Lake again, from the same files. Give the
        files of each module that are not the same each time."""
        found = {n: set() for n in roots}
        todo = roots
        for attempt in range(LAKE_TRIES):
            if not todo:
                break
            side = f"lake{step}-{attempt}"
            self.clear(todo)
            self.build(todo, use_zan=False)
            self.take(todo, side)
            self.put(todo, "lake")
            for name in todo:
                found[name].update(self.differing(name, "lake", side))
            todo = [n for n in todo if set(differ[n]) - found[n]]
        return {n: f for n, f in found.items() if f}

    def show(self, name, files, side):
        """Write the difference of the files to the results."""
        for file in files[:6]:
            one, two = self.saved / "lake" / file, self.saved / side / file
            old = one.read_bytes() if one.exists() else b""
            new = two.read_bytes() if two.exists() else b""
            print(f"{name}, {file}:\n{real.write_diff(self.out / 'diffs', file, old, new)[:3000]}", flush=True)

    def with_cache(self, names):
        """How many modules of Lake are the same as in the cache. A trace of
        the cache has only the hash of the inputs."""
        same, inputs, other = 0, 0, []
        for name in names:
            differ = [
                f for f in self.kept(name, "cache")
                if not f.endswith(".trace") and (self.saved / "lake" / f).is_file()
                and (self.saved / "lake" / f).read_bytes() != (self.saved / "cache" / f).read_bytes()
            ]
            if differ:
                other.append(name)
            else:
                same += 1
            hashes = []
            for side in ("cache", "lake"):
                trace = self.saved / side / "lib/lean" / f"{self.base(name)}.trace"
                hashes.append(json.loads(trace.read_text()).get("depHash") if trace.is_file() else None)
            inputs += hashes[0] is not None and hashes[0] == hashes[1]
        return {"same files": same, "same depHash": inputs, "other files": other[:50]}


if __name__ == "__main__":
    main()
