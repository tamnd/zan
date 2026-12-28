#!/usr/bin/env python3
"""Compare `zan pool` with the REPL that it runs, and measure both.

  same ZAN DIR            each `*.in` of the test directory of the REPL gives the
                          same answers from `zan pool` and from the REPL
  speed ZAN DIR           many commands on Mathlib: a pool, one REPL for all,
                          and a new REPL for each
  scale ZAN DIR N...      the memory of pools with N workers, with Mathlib loaded

DIR is a project. `same` reads `DIR/test/*.in`. The REPL that zan built runs
in both cases, so a difference comes from the pool.
"""
import json
import os
import subprocess
import sys
import threading
import time
from pathlib import Path


def answers(text):
    """The JSON objects in `text`. Other text stays as it is."""
    found, rest, reader = [], text, json.JSONDecoder()
    while rest := rest.lstrip():
        try:
            value, end = reader.raw_decode(rest)
        except ValueError:
            found.append(rest)
            break
        found.append(value)
        rest = rest[end:]
    return found


def run(command, folder, text):
    # Bytes, because Python changes the ends of lines in text on Windows.
    done = subprocess.run(command, cwd=folder, input=text.encode(), timeout=1800,
                          stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    done.stderr = done.stderr.decode(errors="replace")
    return answers(done.stdout.decode()), done


def plain(answer):
    """The answer without the field that only the pool gives."""
    if isinstance(answer, dict):
        answer = {name: value for name, value in answer.items() if name != "status"}
    return answer


def same(zan, folder, more):
    faults = 0
    files = sorted((folder / "test").glob("*.in"), key=lambda file: file.name.encode())
    assert files, f"no tests in {folder}"
    count = 0
    for file in files:
        text = file.read_bytes().decode().replace("\r\n", "\n")
        want, repl = run([zan, "tool", "run", "repl"], folder, text)
        got, pool = run([zan, "pool", *more], folder, text)
        got = [plain(answer) for answer in got]
        count += len(want)
        if got == want and pool.returncode == 0:
            print(f"same   {file.name}: {len(want)} answers")
            continue
        faults += 1
        print(f"FAULT  {file.name}: exit {pool.returncode}, "
              f"{len(want)} answers of the REPL and {len(got)} of the pool")
        for number, (a, b) in enumerate(zip(want + [None] * len(got), got + [None] * len(want))):
            if a != b:
                print(f"  answer {number}\n    REPL: {str(a)[:1500]}\n    pool: {str(b)[:1500]}")
                break
        print("  stderr of the pool:", pool.stderr[-1500:])
        print("  stderr of the REPL:", repl.stderr[-500:])
    print(f"{len(files)} files, {count} answers, {faults} faults")
    return faults


def commands(count):
    """Small proofs, as a program that checks proofs sends them."""
    proofs = [
        "theorem t{n} (a b : ℝ) (h : a < b) : a < (a + b) / 2 := by linarith",
        "theorem t{n} : (2 : ℝ) + {n} = {n} + 2 := by norm_num",
        "theorem t{n} (x : ℝ) : x ^ 2 + {n} > 0 ∨ {n} = 0 := by\n  rcases Nat.eq_zero_or_pos {n} with h | h\n  · right; exact h\n  · left; positivity",
        "theorem t{n} (p : ℕ) (h : p.Prime) (h2 : p ≠ 2) : p % 2 = 1 := by\n  rcases h.eq_two_or_odd with h | h <;> simp_all",
        "theorem t{n} : Nat.gcd {n} 0 = {n} := by simp",
    ]
    return ["import Mathlib\n" + proofs[n % len(proofs)].replace("{n}", str(n)) for n in range(count)]


def tree(root):
    """The process `root` and all processes below it."""
    children = {}
    for file in Path("/proc").glob("[0-9]*/stat"):
        try:
            fields = file.read_text().rsplit(")", 1)[1].split()
        except OSError:
            continue
        children.setdefault(int(fields[1]), []).append(int(file.parent.name))
    found, open_ = [], [root]
    while open_:
        pid = open_.pop()
        found.append(pid)
        open_.extend(children.get(pid, []))
    return found


class Peak(threading.Thread):
    """The peak of the memory of a process and all below it. Pages that
    processes share count one time in all (PSS)."""

    def __init__(self, pid):
        super().__init__(daemon=True)
        self.pid, self.most, self.done = pid, 0, False

    def run(self):
        while not self.done:
            total = 0
            for pid in tree(self.pid):
                try:
                    lines = Path(f"/proc/{pid}/smaps_rollup").read_text().splitlines()
                except OSError:
                    continue
                total += sum(int(line.split()[1]) for line in lines if line.startswith("Pss:"))
            self.most = max(self.most, total)
            time.sleep(0.5)


def measured(command, folder, texts):
    """Send all `texts` and wait for the answers. Give the seconds from the
    first request to the last answer, and the peak in MiB."""
    process = subprocess.Popen(command, cwd=folder, text=True,
                               stdin=subprocess.PIPE, stdout=subprocess.PIPE)
    peak = Peak(process.pid)
    peak.start()
    # The imports are loaded when this has an answer.
    process.stdin.write(json.dumps({"cmd": "import Mathlib"}) + "\n\n")
    process.stdin.flush()
    line = process.stdout.readline()
    assert "env" in line, line
    process.stdout.readline()
    start = time.monotonic()

    def write():
        for text in texts:
            process.stdin.write(text + "\n\n")
        process.stdin.close()

    threading.Thread(target=write, daemon=True).start()
    out = answers(process.stdout.read())
    seconds = time.monotonic() - start
    peak.done = True
    assert process.wait() == 0
    assert len(out) == len(texts), (len(out), len(texts))
    wrong = [answer for answer in out if any(
        message["severity"] == "error" for message in answer.get("messages", [])) or "env" not in answer]
    assert not wrong, wrong[:2]
    return seconds, peak.most // 1024


def speed(zan, folder, more):
    count = 400
    texts = commands(count)
    warm = subprocess.run([zan, "tool", "run", "repl"], cwd=folder, text=True,
                          input=json.dumps({"cmd": texts[0]}) + "\n\n", stdout=subprocess.PIPE)
    assert "env" in warm.stdout, warm.stdout
    rows = []

    # A new process for each request, as many at once as there are CPUs.
    cpus = os.cpu_count()
    few = texts[:4 * cpus]
    todo = list(few)

    def work():
        while todo:
            try:
                text = todo.pop()
            except IndexError:
                return
            subprocess.run([zan, "tool", "run", "repl"], cwd=folder, text=True, check=True,
                           input=json.dumps({"cmd": text}) + "\n\n", stdout=subprocess.PIPE)

    start = time.monotonic()
    threads = [threading.Thread(target=work) for _ in range(cpus)]
    for thread in threads:
        thread.start()
    for thread in threads:
        thread.join()
    seconds = time.monotonic() - start
    rows.append((f"A new REPL for each command, {cpus} at once", len(few), seconds, None))

    # One REPL gets the commands on the environment of the imports.
    short = [json.dumps({"cmd": text.split("\n", 1)[1], "env": 0}) for text in texts]
    seconds, one = measured([zan, "tool", "run", "repl"], folder, short)
    rows.append(("One REPL for all commands", count, seconds, one))

    pool = [zan, "pool", "--import", "Mathlib", *more]
    ids = [json.dumps({"id": n, "cmd": text}) for n, text in enumerate(texts)]
    seconds, most = measured(pool, folder, ids)
    rows.append(("zan pool", count, seconds, most))

    lines = ["| | Commands | Time | Commands per second | Peak memory |", "|---|---|---|---|---|"]
    for name, number, seconds, memory in rows:
        memory = "" if memory is None else f"{memory:,} MiB"
        lines.append(f"| {name} | {number} | {seconds:.1f} s | {number / seconds:.1f} | {memory} |")
    print("\n".join(lines))
    if summary := os.environ.get("GITHUB_STEP_SUMMARY"):
        with open(summary, "a") as file:
            file.write("\n".join(lines) + "\n")
    new, pool = (number / seconds for _, number, seconds, _ in (rows[0], rows[-1]))
    print(f"the pool has {pool / new:.1f} times the commands per second of new processes")
    return int(pool < 5 * new)


# The most memory in MiB that one more worker can need, with Mathlib loaded.
EACH = 150


def ticks(root):
    """The CPU time of `root` and all processes below it."""
    total = 0
    for pid in tree(root):
        try:
            fields = Path(f"/proc/{pid}/stat").read_text().rsplit(")", 1)[1].split()
        except OSError:
            continue
        total += int(fields[11]) + int(fields[12])
    return total


def full(zan, folder, size):
    """The peak memory in MiB of a pool with `size` workers. All of them have
    Mathlib loaded before the first command, and no command can fail."""
    process = subprocess.Popen([zan, "pool", "--import", "Mathlib", "--workers", str(size),
                                "--threads-per-worker", "1", "--worker-mem", "2GiB"],
                               cwd=folder, text=True, stdin=subprocess.PIPE, stdout=subprocess.PIPE)
    peak = Peak(process.pid)
    peak.start()
    old, since, start = -1, time.monotonic(), time.monotonic()
    # No worker loads anything when the CPU time stays the same.
    while len(tree(process.pid)) <= size or time.monotonic() - since < 10:
        assert process.poll() is None, process.returncode
        assert time.monotonic() - start < 1800, "the workers do not get ready"
        time.sleep(1)
        if (now := ticks(process.pid)) > old + 5:
            old, since = now, time.monotonic()
    loaded = peak.most
    texts = commands(4 * size)
    ids = "".join(json.dumps({"id": n, "cmd": text}) + "\n\n" for n, text in enumerate(texts))
    out = answers(process.communicate(ids)[0])
    peak.done = True
    assert process.returncode == 0, process.returncode
    good = [answer for answer in out if "env" in answer and not any(
        message["severity"] == "error" for message in answer.get("messages", []))]
    assert len(good) == len(texts), (len(good), [answer for answer in out if answer not in good][:2])
    return loaded // 1024, peak.most // 1024


def scale(zan, folder, sizes):
    """The memory of pools with `sizes` workers. The files of Mathlib are in
    memory once, so a worker more needs only the memory that Lean itself uses."""
    lines = ["| Workers | Memory with Mathlib loaded | Peak with commands | For each more worker |",
             "|---|---|---|---|"]
    print("\n".join(lines), flush=True)
    first, failed = None, 0
    for size in map(int, sizes):
        loaded, most = full(zan, folder, size)
        first = first or (size, most)
        each = (most - first[1]) / (size - first[0]) if size > first[0] else 0
        failed |= each > EACH
        more = f"{each:,.0f} MiB" if each else ""
        lines.append(f"| {size} | {loaded:,} MiB | {most:,} MiB | {more} |")
        print(lines[-1], flush=True)
    if summary := os.environ.get("GITHUB_STEP_SUMMARY"):
        with open(summary, "a") as file:
            file.write("\n".join(lines) + "\n")
    if failed:
        print(f"FAULT: a worker more needs over {EACH} MiB")
    return int(failed)


if __name__ == "__main__":
    what, zan, folder, *more = sys.argv[1:]
    # The output of Lake for the build of the REPL is not part of a test.
    checks = {"same": same, "speed": speed, "scale": scale}
    sys.exit(min(1, checks[what](str(Path(zan).resolve()), Path(folder).resolve(), more)))
