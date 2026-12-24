"""Stop Lake in the middle of a build, and check that the next build is good.

Usage: python -I run.py ZAN WORK OUT

ZAN is a zan binary. WORK is an empty directory for the project, and OUT gets
the table of the results.

The project `slow` has 24 modules in four chains, with no dependencies. Each
module runs `#eval` on a loop for about 3 seconds, so Lake has up to four
`lean` processes at a time. The script first builds the project twice from a
clean state. A file of `.lake/build` that is not the same in the two builds is
left out of the comparison, and the table gives the count.

Then each round starts from a clean copy of the project at the same path, and
stops Lake when a given number of modules is built:

- kill (Unix): `lake build` runs in its own process group, and the script
  sends SIGKILL to the group.
- change: `zan watch` runs. The script writes `Slow.lean` again with the same
  text, so zan stops Lake and starts a new round. The `lean` processes of the
  stopped round must be gone when zan says that it stopped the build. The
  script stops zan after the new round ends.
- ctrl-c: `zan watch` runs, and the script sends Ctrl-C (SIGINT on Unix,
  Ctrl-Break on Windows). zan must exit with 0, and the `lean` processes must
  be gone.

The project has no `lake-manifest.json`, so Lake writes one at the start of
the first build of `zan watch`. zan may stop that build once for it, but not
a second time.

After the stop, no `lean` or `lake` may run. The script then runs `lake build`
to the end (not after a change round, where zan did it), and
`lake build --no-build` must find nothing to build. Each file of `.lake/build`
must then be the same as in the clean build.

The exit status is 0 only if each round passed, and if Lake was still building
in at least half of the rounds at the time of the stop.
"""

import hashlib
import os
import pathlib
import random
import shutil
import signal
import subprocess
import sys
import time

TOOLCHAIN = "leanprover/lean4:v4.37.1"
MODULES = 24
CHAINS = 4
SECONDS_PER_MODULE = 3.0
WINDOWS = os.name == "nt"
EXE = ".exe" if WINDOWS else ""


def main():
    zan, work, out = (pathlib.Path(arg).resolve() for arg in sys.argv[1:4])
    out.mkdir(parents=True, exist_ok=True)
    random.seed(20261224)
    run([zan, "toolchain", "install", TOOLCHAIN])

    src = work / "src"
    write_project(src, 1000)
    lean = which(zan, src, "lean")
    lake = which(zan, src, "lake")
    loops = calibrate(lean, work / "calibrate")
    write_project(src, loops)

    project = work / "slow"
    clean = []
    for _ in range(2):
        fresh(src, project)
        start = time.monotonic()
        run([zan, "build", "Slow"], cwd=project)
        clean.append((build_files(project), time.monotonic() - start))
    (first, took), (second, _) = clean
    if set(first) != set(second):
        sys.exit(f"the two clean builds have other files: {sorted(set(first) ^ set(second))}")
    unstable = sorted(path for path in first if first[path] != second[path])
    print(f"A clean build takes {took:.1f} s. {len(unstable)} of {len(first)} files differ between two clean builds.")

    rounds = []
    targets = [1, 5, 9, 13, 17, 21]
    if not WINDOWS:
        for target in targets:
            rounds.append(("kill", target))
    for target in targets[:4]:
        rounds.append(("change", target))
    for target in [3, 15]:
        rounds.append(("ctrl-c", target))

    rows = []
    for kind, target in rounds:
        fresh(src, project)
        row = {"kind": kind, "target": target}
        try:
            if kind == "kill":
                kill_round(lake, project, target, row)
            elif kind == "change":
                change_round(zan, project, target, row, out)
            else:
                ctrl_c_round(zan, project, target, row, out)
            check_after(lake, project, first, unstable, row, build=kind != "change")
            row["result"] = "pass"
        except Failure as e:
            row["result"] = f"FAIL: {e}"
        print(row, flush=True)
        rows.append(row)

    write_table(out / "table.md", rows, took, len(first), unstable, loops)
    failed = [row for row in rows if row["result"] != "pass"]
    hits = [row for row in rows if row.get("running", 0) > 0]
    if failed:
        sys.exit(f"{len(failed)} of {len(rows)} rounds failed")
    if len(hits) * 2 < len(rows):
        sys.exit(f"Lake was building in only {len(hits)} of {len(rows)} rounds")


class Failure(Exception):
    """A round did not pass."""


def run(args, cwd=None, check=True):
    """Run a command, and stop the script if it fails."""
    done = subprocess.run([str(arg) for arg in args], cwd=cwd, capture_output=True, text=True)
    if check and done.returncode != 0:
        sys.exit(f"{args} failed with {done.returncode}:\n{done.stdout}\n{done.stderr}")
    return done


def which(zan, project, tool):
    path = run([zan, "toolchain", "which", tool], cwd=project).stdout.strip()
    return pathlib.Path(path)


def module_text(index, loops):
    lines = []
    if index >= CHAINS:
        lines.append(f"import Slow.M{index - CHAINS}")
    lines += [
        "",
        f"def work{index} (n : Nat) : Nat := Id.run do",
        f"  let mut s := {index}",
        "  for j in [0:n] do",
        "    s := (s * 31 + j) % 1000003",
        "  return s",
        "",
        f"#eval work{index} {loops}",
        "",
    ]
    return "\n".join(lines)


def write_project(dir, loops):
    if dir.exists():
        shutil.rmtree(dir)
    (dir / "Slow").mkdir(parents=True)
    (dir / "lean-toolchain").write_text(TOOLCHAIN + "\n")
    (dir / "lakefile.toml").write_text(
        'name = "slow"\ndefaultTargets = ["Slow"]\n\n[[lean_lib]]\nname = "Slow"\n'
    )
    for index in range(MODULES):
        (dir / "Slow" / f"M{index}.lean").write_text(module_text(index, loops))
    imports = "".join(f"import Slow.M{index}\n" for index in range(MODULES - CHAINS, MODULES))
    (dir / "Slow.lean").write_text(imports)


def calibrate(lean, dir):
    """The loop count that makes the loop of one module take about 3 seconds.

    The start of `lean` is not part of the loop: on Windows it takes about
    one second, and with it in the time the modules were too fast.
    """
    dir.mkdir(parents=True, exist_ok=True)
    file = dir / "Cal.lean"

    def took(loops):
        file.write_text(module_text(0, loops))
        start = time.monotonic()
        run([lean, file])
        return time.monotonic() - start

    base = min(took(1) for _ in range(3))
    loops = 1_000_000
    while True:
        spent = took(loops) - base
        if spent > 1.0:
            break
        loops *= 4
    loops = int(loops * SECONDS_PER_MODULE / spent)
    print(f"{loops} loops take about {SECONDS_PER_MODULE} s, and lean starts in {base:.1f} s")
    return loops


def fresh(src, project):
    if project.exists():
        shutil.rmtree(project)
    shutil.copytree(src, project)


def build_files(project):
    """The hash of each file in `.lake/build`."""
    root = project / ".lake" / "build"
    files = {}
    for path in sorted(root.rglob("*")):
        if path.is_file():
            files[path.relative_to(root).as_posix()] = hashlib.sha256(path.read_bytes()).hexdigest()
    return files


def oleans(project):
    return len(list((project / ".lake" / "build" / "lib" / "lean").rglob("*.olean")))


def windows_processes():
    """The pid and the name of each process, from a snapshot of the system."""
    import ctypes
    from ctypes import wintypes

    class Entry(ctypes.Structure):
        _fields_ = [
            ("dwSize", wintypes.DWORD),
            ("cntUsage", wintypes.DWORD),
            ("th32ProcessID", wintypes.DWORD),
            ("th32DefaultHeapID", ctypes.c_size_t),
            ("th32ModuleID", wintypes.DWORD),
            ("cntThreads", wintypes.DWORD),
            ("th32ParentProcessID", wintypes.DWORD),
            ("pcPriClassBase", ctypes.c_long),
            ("dwFlags", wintypes.DWORD),
            ("szExeFile", ctypes.c_wchar * 260),
        ]

    kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
    kernel32.CreateToolhelp32Snapshot.restype = wintypes.HANDLE
    kernel32.CreateToolhelp32Snapshot.argtypes = [wintypes.DWORD, wintypes.DWORD]
    kernel32.Process32FirstW.argtypes = [wintypes.HANDLE, ctypes.POINTER(Entry)]
    kernel32.Process32NextW.argtypes = [wintypes.HANDLE, ctypes.POINTER(Entry)]
    kernel32.CloseHandle.argtypes = [wintypes.HANDLE]
    snap_process = 0x2
    snapshot = kernel32.CreateToolhelp32Snapshot(snap_process, 0)
    if snapshot is None or snapshot == ctypes.c_void_p(-1).value:
        raise OSError(ctypes.get_last_error(), "CreateToolhelp32Snapshot failed")
    found = []
    try:
        entry = Entry()
        entry.dwSize = ctypes.sizeof(Entry)
        ok = kernel32.Process32FirstW(snapshot, ctypes.byref(entry))
        while ok:
            found.append((entry.th32ProcessID, entry.szExeFile))
            ok = kernel32.Process32NextW(snapshot, ctypes.byref(entry))
    finally:
        kernel32.CloseHandle(snapshot)
    return found


def lean_processes():
    """The pids of the `lean` and `lake` processes, with their names."""
    found = {}
    if WINDOWS:
        for pid, exe in windows_processes():
            name = exe.lower().removesuffix(".exe")
            if name in ("lean", "lake"):
                found[pid] = name
    else:
        listing = run(["ps", "-A", "-o", "pid=,stat=,comm="]).stdout
        for line in listing.split("\n"):
            parts = line.split(None, 2)
            if len(parts) == 3 and not parts[1].startswith("Z"):
                name = os.path.basename(parts[2].strip())
                if name in ("lean", "lake"):
                    found[int(parts[0])] = name
    return found


def count_lean(running):
    """The number of `lean` processes in `running`. With none, show the names
    that look like Lean, so that a wrong name shows in the log."""
    count = sum(1 for name in running.values() if name == "lean")
    if count == 0 and WINDOWS:
        names = sorted({exe for _, exe in windows_processes() if "lea" in exe.lower() or "lak" in exe.lower()})
        print(f"no lean.exe runs. Names like it: {names}", flush=True)
    return count


def wait_gone(pids, limit):
    """Wait until none of `pids` runs. The result is the pids that stay."""
    end = time.monotonic() + limit
    while True:
        left = set(pids) & set(lean_processes())
        if not left or time.monotonic() > end:
            return left
        time.sleep(0.05)


def wait_for(what, ready, limit, proc=None):
    end = time.monotonic() + limit
    while not ready():
        if proc is not None and proc.poll() is not None:
            raise Failure(f"zan exited with {proc.returncode} before {what}")
        if time.monotonic() > end:
            raise Failure(f"no {what} in {limit} s")
        time.sleep(0.02)


def wait_target(project, target, proc):
    """Wait until `target` modules are built, then a random part of a module."""
    wait_for(f"{target} built modules", lambda: oleans(project) >= target, 600, proc)
    time.sleep(random.uniform(0, SECONDS_PER_MODULE))


def kill_round(lake, project, target, row):
    proc = subprocess.Popen(
        [str(lake), "build", "Slow"],
        cwd=project,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
        start_new_session=True,
    )
    wait_target(project, target, proc)
    running = lean_processes()
    row["built"] = oleans(project)
    row["running"] = count_lean(running)
    try:
        os.killpg(proc.pid, signal.SIGKILL)
    except (ProcessLookupError, PermissionError):
        # Lake already ended. On macOS, killpg gives EPERM when the group
        # has only a zombie left.
        pass
    proc.wait()
    left = wait_gone(running, 5)
    if left:
        raise Failure(f"processes {sorted(left)} run after the kill")


def start_watch(zan, project, err):
    flags = subprocess.CREATE_NEW_PROCESS_GROUP if WINDOWS else 0
    return subprocess.Popen(
        [str(zan), "watch", "Slow"],
        cwd=project,
        stdin=subprocess.DEVNULL,
        stdout=subprocess.DEVNULL,
        stderr=err,
        creationflags=flags,
        start_new_session=not WINDOWS,
    )


def ctrl_c(proc):
    proc.send_signal(signal.CTRL_BREAK_EVENT if WINDOWS else signal.SIGINT)


def stop_watch(proc, err_path):
    ctrl_c(proc)
    try:
        code = proc.wait(60)
    except subprocess.TimeoutExpired:
        proc.kill()
        proc.wait()
        raise Failure(f"zan did not stop after Ctrl-C: {err_path.read_text()}")
    if code != 0:
        raise Failure(f"zan exited with {code}: {err_path.read_text()}")


def change_round(zan, project, target, row, out):
    err_path = out / f"change-{target}.err"
    with open(err_path, "w") as err:
        proc = start_watch(zan, project, err)
        try:
            wait_target(project, target, proc)
            running = lean_processes()
            row["built"] = oleans(project)
            row["running"] = count_lean(running)
            root = project / "Slow.lean"
            root.write_bytes(root.read_bytes())
            stopped = "zan stopped the build."
            wait_for("stop of the build", lambda: stopped in err_path.read_text(), 60, proc)
            # zan kills the group or the job before it prints the line.
            left = wait_gone(running, 2)
            if left:
                raise Failure(f"processes {sorted(left)} of the stopped build still run")
            done = "Build finished in"
            wait_for("end of the new build", lambda: done in err_path.read_text(), 600, proc)
            stop_watch(proc, err_path)
            manifest_restarts(err_path, row)
        finally:
            if proc.poll() is None:
                proc.kill()
                proc.wait()


def ctrl_c_round(zan, project, target, row, out):
    err_path = out / f"ctrl-c-{target}.err"
    with open(err_path, "w") as err:
        proc = start_watch(zan, project, err)
        try:
            wait_target(project, target, proc)
            running = lean_processes()
            row["built"] = oleans(project)
            row["running"] = count_lean(running)
            stop_watch(proc, err_path)
            left = wait_gone(running, 2)
            if left:
                raise Failure(f"processes {sorted(left)} run after zan exited")
            manifest_restarts(err_path, row)
        finally:
            if proc.poll() is None:
                proc.kill()
                proc.wait()


def manifest_restarts(err_path, row):
    """The project has no `lake-manifest.json`, and Lake writes one at the
    start of the first build. zan may stop that build once, but not again."""
    count = err_path.read_text().count("lake-manifest.json changed")
    row["manifest"] = count
    if count > 1:
        raise Failure(f"the manifest stopped {count} builds: {err_path.read_text()}")


def check_after(lake, project, clean, unstable, row, build):
    left = wait_gone(lean_processes(), 5)
    if left:
        raise Failure(f"processes {sorted(left)} still run")
    if build:
        done = run([lake, "build", "Slow"], cwd=project, check=False)
        if done.returncode != 0:
            raise Failure(f"lake build failed with {done.returncode}: {done.stdout}{done.stderr}")
    done = run([lake, "build", "--no-build", "Slow"], cwd=project, check=False)
    if done.returncode != 0:
        raise Failure(f"lake build --no-build found work ({done.returncode}): {done.stdout}{done.stderr}")
    files = build_files(project)
    if set(files) != set(clean):
        raise Failure(f"other files than the clean build: {sorted(set(files) ^ set(clean))}")
    differ = [path for path in clean if path not in unstable and files[path] != clean[path]]
    if differ:
        raise Failure(f"files differ from the clean build: {differ}")
    row["compared"] = len(clean) - len(unstable)


def write_table(path, rows, took, count, unstable, loops):
    lines = [
        f"## Stop Lake in the middle of a build ({sys.platform})",
        "",
        f"A clean build of {MODULES} modules takes {took:.1f} s, with {loops} loops in each module.",
        f"It makes {count} files in `.lake/build`. {len(unstable)} of them differ between two clean builds"
        + (f": {', '.join(unstable)}." if unstable else "."),
        "",
        "| Round | Stop after | Built at the stop | `lean` running | Stops by the manifest | Files compared | Result |",
        "|---|---|---|---|---|---|---|",
    ]
    for row in rows:
        lines.append(
            f"| {row['kind']} | {row['target']} | {row.get('built', '')} | {row.get('running', '')}"
            f" | {row.get('manifest', '')} | {row.get('compared', '')} | {row['result']} |"
        )
    path.write_text("\n".join(lines) + "\n")
    print(path.read_text())


if __name__ == "__main__":
    main()
