"""The cache of compiled object files, with a program that imports Mathlib.

Usage: python3 -I run.py ZAN TAG WORK RESULTS

The steps:

1. Make a project on Mathlib with an executable that imports a part of
   Mathlib, get the build files of Mathlib from the cache, and run the
   program with `zan run`. Lake compiles the C files of all modules that the
   program needs, and zan puts the object files into its store.
2. Make the same project in another directory. `zan run` must compile no C
   file of a package: all object files come from the store. The program must
   print the same, and `lake build --no-build` must find nothing to do.
3. Remove the object files of the second project and compile them again with
   Lake alone. Each object file and `.hash` file must have the same bytes as
   the one from the store, and each `.trace` file the same content, except
   for the log of Lake.
4. Change the program. `zan run` must compile only its own C file.
"""

import json
import os
import pathlib
import re
import subprocess
import sys
import time

MAIN = """import Mathlib.Data.Nat.Factorial.Basic

def main (args : List String) : IO Unit :=
  IO.println s!"{args} {Nat.factorial 20}"
"""
EXE = '\n[[lean_exe]]\nname = "tool"\nroot = "Main"\n'
ANSWER = "[a, b] 2432902008176640000"
BUILT = re.compile(r"Built (\S+):c\.o")


def main():
    zan, tag, work, results = sys.argv[1:]
    sys.stdout.reconfigure(encoding="utf-8")
    zan = pathlib.Path(zan).resolve()
    work = pathlib.Path(work).resolve()
    results = pathlib.Path(results)
    results.mkdir(parents=True, exist_ok=True)
    env = {**os.environ, "ZAN_CACHE_DIR": str(work / "store")}
    faults = []

    one = make(zan, tag, work / "one", env)
    first = program(zan, one, env, faults)
    compiled = BUILT.findall(first["log"])
    if not any(name.startswith("Mathlib.") for name in compiled):
        faults.append(f"the first build compiled no file of Mathlib: {compiled[:5]}")

    two = make(zan, tag, work / "two", env)
    second = program(zan, two, env, faults)
    again = [name for name in BUILT.findall(second["log"]) if name != "Main"]
    if again:
        faults.append(f"the second project compiled {len(again)} files again: {again[:5]}")
    if "from the store" not in second["log"]:
        faults.append("the second project took nothing from the store")
    lake = lake_of(zan, two, env)
    done = run([lake, "build", "--no-build", "tool"], two, env, check=False)
    if done.returncode != 0:
        faults.append(f"Lake wants to build after zan: {done.stdout}{done.stderr}")

    restored = objects(two)
    if len(restored) != len(compiled):
        faults.append(f"{len(restored)} object files, but Lake compiled {len(compiled)}")
    for file in restored:
        for end in ["", ".hash", ".trace"]:
            os.remove(two / f"{file}{end}")
    run([zan, "build", "tool"], two, {**env, "ZAN_OBJECT_CACHE": "0"})
    differ = compare(restored, objects(two))
    if differ:
        faults.append(f"{len(differ)} files differ from those of Lake: {differ[:5]}")

    (two / "Main.lean").write_text(MAIN.replace("{args}", "{args.reverse}"), encoding="utf-8")
    third = run([zan, "run", "-v", "tool", "b", "a"], two, env)
    if third.stdout.strip() != ANSWER:
        faults.append(f"after an edit: {third.stdout}")
    if BUILT.findall(third.stderr) != ["Main"]:
        faults.append(f"after an edit, Lake compiled {BUILT.findall(third.stderr)[:5]}")

    lines = [
        f"## Object files with Lean {tag} ({sys.platform})",
        "",
        f"The program needs {len(compiled)} C files. The first project compiled them in"
        f" {first['seconds']:.0f} s with the rest of the build.",
        f"The second project compiled {len(again)} C files of packages, and its build took"
        f" {second['seconds']:.0f} s.",
        f"{len(differ)} of {len(restored)} object files differ from those that Lake makes.",
        "",
        *(f"- FAULT: {fault}" for fault in faults),
        "" if faults else "No faults.",
    ]
    text = "\n".join(lines) + "\n"
    (results / "table.md").write_text(text, encoding="utf-8")
    print(text)
    for name, step in [("first", first), ("second", second), ("third", {"log": third.stderr})]:
        (results / f"{name}.log").write_text(step["log"], encoding="utf-8")
    if faults:
        sys.exit("the object cache is not right, see above")


def make(zan, tag, new, env):
    """A project on Mathlib with the build files of Mathlib."""
    new.mkdir(parents=True)
    run([zan, "new", "use", f"--mathlib={tag}", "--no-artifacts"], new, env)
    project = new / "use"
    with open(project / "lakefile.toml", "a", encoding="utf-8", newline="\n") as file:
        file.write(EXE)
    (project / "Main.lean").write_text(MAIN, encoding="utf-8", newline="\n")
    run([zan, "cache", "get"], project, env)
    return project


def program(zan, project, env, faults):
    """Build and run the program."""
    start = time.monotonic()
    done = run([zan, "run", "-v", "tool", "a", "b"], project, env)
    seconds = time.monotonic() - start
    if done.stdout.strip() != ANSWER:
        faults.append(f"the program printed {done.stdout!r}")
    return {"log": done.stderr, "seconds": seconds}


def objects(project):
    """The hash file, the trace and the bytes of each object file."""
    out = {}
    for ir in [project / ".lake/build/ir", *project.glob(".lake/packages/*/.lake/build/ir")]:
        for file in ir.rglob("*.c.o.*"):
            if file.name.endswith((".trace", ".hash")):
                continue
            trace = json.loads(read(file, ".trace"))
            trace.pop("log")
            out[file.relative_to(project).as_posix()] = (
                file.read_bytes(), read(file, ".hash"), trace,
            )
    return out


def read(file, end):
    return file.with_name(file.name + end).read_text(encoding="utf-8")


def compare(ours, lakes):
    """The files of zan that are not the same as those of Lake."""
    differ = sorted(ours.keys() ^ lakes.keys())
    for file in sorted(ours.keys() & lakes.keys()):
        for part, a, b in zip(["object", "hash", "trace"], ours[file], lakes[file]):
            if a != b:
                if not differ and part == "trace":
                    print(f"{file}\nzan:  {json.dumps(a)}\nLake: {json.dumps(b)}")
                differ.append(f"{file} ({part})")
    return differ


def lake_of(zan, project, env):
    return run([zan, "toolchain", "which", "lake"], project, env).stdout.strip()


def run(args, cwd, env, check=True):
    done = subprocess.run(
        [str(arg) for arg in args], cwd=cwd, env=env, capture_output=True,
        encoding="utf-8", errors="replace",
    )
    if check and done.returncode != 0:
        sys.exit(f"{args} in {cwd}: exit code {done.returncode}\n{done.stdout}\n{done.stderr[-8000:]}")
    return done


main()
