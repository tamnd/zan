"""Build a project from the copies of `zan vendor`, with a real Lake.

Usage: python3 -I run.py ZAN TAG WORK [MATHLIB]

ZAN is a zan binary, TAG a Lean release and WORK an empty directory. The
project `app` requires `a` and `b`, two Git repositories, and `a` requires
`c`. The repositories are on the disk. LAKE_PKG_URL_MAP has the place of `c`,
because zan does not take a `file://` URL from a package. The project names the
other two itself: with the map, Lake warns in each build that the URL in the
lakefile is not the URL in the manifest. MATHLIB is a tag of Mathlib for the
last step.

1. `zan vendor` copies the three packages. Then the script renames the
   repositories, removes `.lake/packages` and the packages in the store of
   zan, and builds with `lake build` alone. The program must have the right
   output, and Lake must not make a clone.
2. `zan build` finds nothing to build after Lake (see `idle`). After `lake clean` it is
   the other way round: `zan build` builds, and Lake finds nothing.
3. An edit in a copy: Lake and `zan build` see it, `zan vendor --check`
   fails, and `zan vendor` keeps it.
4. A new commit of `a`: `zan update` changes the manifest only, and the
   build still uses the old copy with a warning. After `zan vendor`, Lake
   builds the new commit.
5. A Git clone of the project, which has no `.lake`, and an empty store:
   `zan vendor` with no network makes it build from its copies.
6. With no copies and no overrides, Lake builds from Git again.
7. With MATHLIB: a project on Mathlib builds from the copies. `zan cache
   get` puts the files of Mathlib into them, and Lake compiles no module of
   Mathlib.
"""

import hashlib
import json
import os
import pathlib
import re
import shutil
import stat
import subprocess
import sys

OVERRIDES = ".lake/package-overrides.json"
FAULTS = []


def main():
    zan, tag, work = sys.argv[1:4]
    sys.stdout.reconfigure(encoding="utf-8")
    zan = pathlib.Path(zan).resolve()
    work = pathlib.Path(work).resolve()
    work.mkdir(parents=True, exist_ok=True)
    config = work / "gitconfig"
    write(config, "[user]\nname = zan\nemail = zan@example.invalid\n"
          "[init]\ndefaultBranch = main\n[protocol \"file\"]\nallow = always\n"
          "[core]\nautocrlf = false\nlongpaths = true\n")
    env = {**os.environ, "GIT_CONFIG_GLOBAL": str(config), "GIT_CONFIG_NOSYSTEM": "1",
           "ZAN_CACHE_DIR": str(work / "store")}
    toolchain = f"leanprover/lean4:{tag}"
    run([zan, "toolchain", "install", toolchain], work, env)
    small(Tools(zan, toolchain, work, env))
    if len(sys.argv) > 4:
        mathlib(Tools(zan, toolchain, work, env), sys.argv[4])
    for fault in FAULTS:
        print(f"FAULT: {fault}")
    print(f"{len(FAULTS)} faults")
    sys.exit(1 if FAULTS else 0)


class Tools:
    """zan and the real Lake, with a store that `fresh_store` empties."""

    def __init__(self, zan, toolchain, work, env):
        self.zan_file, self.toolchain, self.work, self.env = zan, toolchain, work, env
        write(work / "any/lean-toolchain", toolchain + "\n")
        found = run([zan, "toolchain", "which", "lake"], work / "any", env)
        self.lake_file = found.stdout.strip()

    def fresh_store(self):
        """Keep only Lean in the store: no package can come from it."""
        for entry in (self.work / "store").iterdir():
            if entry.is_dir() and entry.name not in ("objects-v1", "trees-v1", "toolchains-v1"):
                remove(entry)

    def zan(self, args, cwd, code=0):
        return self.must([self.zan_file, *args], cwd, code)

    def lake(self, args, cwd, code=0):
        return self.must([self.lake_file, *args], cwd, code)

    def must(self, args, cwd, code):
        done = run(args, cwd, self.env, check=False)
        text = done.stdout + done.stderr
        if done.returncode != code:
            FAULTS.append(f"{args[1:]} in {cwd.name}: exit code {done.returncode}, not {code}:\n{text}")
        return text


def small(tools):
    up, app = tools.work / "up", tools.work / "app"
    urls = {name: (up / name).as_uri() for name in "abc"}
    tools.env = {**tools.env, "LAKE_PKG_URL_MAP": json.dumps({"c": urls["c"]})}
    for name, needs in [("c", []), ("b", []), ("a", ["c"])]:
        package(tools, up / name, name, {need: f"https://up.invalid/{need}" for need in needs})
    write_project(app, "app", {name: urls[name] for name in "ab"}, tools.toolchain)
    write(app / "Main.lean", "import A\nimport B\ndef main : IO Unit := IO.println s!\"{a} {b}\"\n")
    with open(app / "lakefile.toml", "a", encoding="utf-8", newline="\n") as file:
        file.write('\n[[lean_exe]]\nname = "tool"\nroot = "Main"\n')
    write(app / ".gitignore", ".lake\n")
    git(tools, app, "init", "-q")
    tools.fresh_store()
    tools.zan(["update"], app)
    manifest = (app / "lake-manifest.json").read_bytes()

    step("1: Lake alone builds from the copies")
    print(tools.zan(["vendor"], app))
    tools.zan(["vendor", "--check"], app)
    expect((app / "lake-manifest.json").read_bytes() == manifest, "zan vendor changed the manifest")
    gone = tools.work / "gone"
    up.rename(gone)
    remove(app / ".lake/packages")
    tools.fresh_store()
    tools.lake(["build", "tool"], app)
    answer(tools, app, "a1c1 b1", "the copies")
    expect(not (app / ".lake/packages").exists(), "Lake made a clone")
    expect((app / "vendor/a/.lake/build").is_dir(), "Lake did not build in the copy")

    step("2: no work after the other tool")
    text = tools.zan(["build", "tool", "--offline"], app)
    print(text)
    idle(tools, text)
    tools.lake(["build", "--no-build", "tool"], app)
    remove(app / ".lake/build")
    for name in "abc":
        remove(app / f"vendor/{name}/.lake")
    tools.zan(["build", "tool", "--offline"], app)
    tools.lake(["build", "--no-build", "tool"], app)
    answer(tools, app, "a1c1 b1", "the build of zan")

    step("3: an edit in a copy")
    write(app / "vendor/b/B.lean", source("b", "9", []))
    tools.lake(["build", "--no-build", "tool"], app, 3)
    tools.zan(["build", "tool", "--offline"], app)
    answer(tools, app, "a1c1 b9", "the edit")
    text = tools.zan(["vendor", "--check"], app, 1)
    expect("vendor/b does not have the files of its commit" in text, f"--check says: {text}")
    text = tools.zan(["vendor", "--offline"], app)
    print(text)
    expect("vendor has changes in b" in text, f"zan vendor says: {text}")
    expect('"b9"' in (app / "vendor/b/B.lean").read_text(encoding="utf-8"), "zan vendor lost the edit")
    write(app / "vendor/b/B.lean", source("b", "1", []))
    tools.zan(["vendor", "--check"], app)

    step("4: a new commit")
    gone.rename(up)
    write(up / "a/A.lean", source("a", "2", ["c"]))
    git(tools, up / "a", "commit", "-q", "-a", "-m", "two")
    tools.zan(["update", "a"], app)
    tools.zan(["vendor", "--check"], app, 1)
    text = tools.zan(["build", "tool"], app)
    print(text)
    expect("the copy of a is not at the commit of the manifest" in text, f"zan build says: {text}")
    answer(tools, app, "a1c1 b1", "the old copy")
    text = tools.zan(["vendor"], app)
    print(text)
    expect("copied 1" in text, f"zan vendor says: {text}")
    tools.lake(["build", "tool"], app)
    answer(tools, app, "a2c1 b1", "the new commit")

    step("5: a clone of the project")
    git(tools, app, "add", "-A")
    git(tools, app, "commit", "-q", "-m", "copies")
    tracked = git(tools, app, "ls-files").split()
    expect("vendor/zan-vendor.json" in tracked and "vendor/a/A.lean" in tracked, f"Git has {tracked}")
    expect(not [file for file in tracked if ".lake" in file], f"Git has {tracked}")
    clone = tools.work / "clone"
    git(tools, tools.work, "clone", "-q", str(app), str(clone))
    up.rename(gone)
    tools.fresh_store()
    print(tools.zan(["vendor", "--offline"], clone))
    tools.lake(["build", "tool"], clone)
    answer(tools, clone, "a2c1 b1", "the clone")
    expect(not (clone / ".lake/packages").exists(), "Lake made a clone of a package")
    expect(git(tools, clone, "status", "--porcelain") == "", "zan vendor changed a file of the clone")

    step("6: back to Git")
    gone.rename(up)
    remove(app / "vendor")
    os.remove(app / OVERRIDES)
    tools.lake(["build", "tool"], app)
    answer(tools, app, "a2c1 b1", "Git")
    expect((app / ".lake/packages/a").is_dir(), "Lake has no clone of a")


def mathlib(tools, tag):
    step("7: a project on Mathlib")
    new = tools.work / "new"
    new.mkdir()
    tools.fresh_store()
    tools.zan(["new", "use", f"--mathlib={tag}", "--no-artifacts"], new)
    use = new / "use"
    print(tools.zan(["vendor"], use))
    remove(use / ".lake/packages")
    module = next(file for file in use.rglob("*.lean") if ".lake" not in file.parts
                  and "vendor" not in file.parts and file.name != "lakefile.lean")
    write(module, "import Mathlib.Data.Nat.Factorial.Basic\nexample : Nat.factorial 3 = 6 := rfl\n")
    before = contents(use / "vendor")
    print(tools.zan(["cache", "get"], use)[-1500:])
    text = tools.lake(["build", "-v"], use)
    built = re.findall(r"Built (\S+)", text)
    compiled = [name for name in built if name.split(".")[0] in ("Mathlib", "Batteries", "Aesop")]
    print(f"Lake built {built[:10]}")
    expect(not compiled, f"Lake compiled {len(compiled)} modules of packages: {compiled[:5]}")
    expect(built, f"Lake built nothing: {text[-3000:]}")
    expect(not (use / ".lake/packages").exists(), "there is a clone in .lake/packages")
    idle(tools, tools.zan(["build", "--offline"], use))
    after = contents(use / "vendor")
    changed = sorted(name for name in before.keys() | after.keys()
                     if before.get(name) != after.get(name))
    print(f"Files that the build changed in vendor: {changed[:20]}")
    tools.zan(["vendor", "--check"], use)


def contents(where):
    """The checksum of each file, without the build files."""
    return {file.relative_to(where).as_posix(): hashlib.sha256(file.read_bytes()).hexdigest()
            for file in where.rglob("*") if file.is_file() and ".lake" not in file.parts}


def source(name, number, needs):
    lines = [f"import {need.upper()}\n" for need in needs]
    value = " ++ ".join([f'"{name}{number}"', *needs])
    return "".join(lines) + f"def {name} := {value}\n"


def package(tools, where, name, needs):
    write_project(where, name, needs, tools.toolchain)
    with open(where / "lakefile.toml", "a", encoding="utf-8", newline="\n") as file:
        file.write(f'\n[[lean_lib]]\nname = "{name.upper()}"\n')
    write(where / f"{name.upper()}.lean", source(name, "1", needs))
    write(where / ".gitignore", "/.lake\n")
    git(tools, where, "init", "-q")
    git(tools, where, "add", "-A")
    git(tools, where, "commit", "-q", "-m", "one")


def write_project(where, name, requires, toolchain):
    text = f'name = "{name}"\n'
    for need, url in requires.items():
        text += f'\n[[require]]\nname = "{need}"\ngit = "{url}"\nrev = "main"\n'
    write(where / "lakefile.toml", text)
    write(where / "lean-toolchain", toolchain + "\n")


def answer(tools, project, expected, what):
    """The program that is built now prints `expected`."""
    name = "tool.exe" if os.name == "nt" else "tool"
    program = project / ".lake/build/bin" / name
    if not program.is_file():
        FAULTS.append(f"{what}: there is no program")
        return
    said = run([program], project, tools.env, check=False).stdout.strip()
    print(f"{what}: {said}")
    expect(said == expected, f"{what}: the program printed {said!r}, not {expected!r}")


def idle(tools, text):
    """`zan build` had nothing to build. Before v4.32.0, zan leaves the
    answer to Lake."""
    minor = int(tools.toolchain.split(":v4.")[1].split(".")[0])
    said = "Up to date" if minor >= 32 else "Build completed successfully"
    expect(said in text and "Built" not in text, f"zan builds after Lake: {text}")


def step(text):
    print(f"\n== {text}", flush=True)


def expect(holds, fault):
    if not holds:
        FAULTS.append(fault)


def git(tools, where, *args):
    return run(["git", *args], where, tools.env).stdout.strip()


def write(file, text):
    file.parent.mkdir(parents=True, exist_ok=True)
    file.write_text(text, encoding="utf-8", newline="\n")


def remove(tree):
    """Remove a directory, also with the read-only files of Git."""

    def writable(function, name, _):
        os.chmod(name, stat.S_IWRITE)
        function(name)

    if tree.exists():
        shutil.rmtree(tree, onerror=writable)


def run(args, cwd, env, check=True):
    done = subprocess.run(
        [str(arg) for arg in args], cwd=cwd, env=env, capture_output=True,
        encoding="utf-8", errors="replace", timeout=3000, check=False,
    )
    if check and done.returncode != 0:
        sys.exit(f"{args} in {cwd}: exit code {done.returncode}\n{done.stdout}\n{done.stderr[-8000:]}")
    return done


main()
