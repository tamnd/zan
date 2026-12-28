"""Use a zan with a version of Lean that came out after it.

Usage: python -I check.py ZAN LEAN WORK

ZAN is a released zan, LEAN is a tag of Lean such as `v4.38.0`, and WORK is
an empty directory. The script does what a user does in the first hour: make
a project, build it, run it, change it, and break it. If Mathlib has a tag
with the same name, it does so with Mathlib too. After each good build, the
Lake of that version must find nothing to do.

The exit code is 1 at the first step that fails.
"""

import os
import pathlib
import re
import subprocess
import sys

BUILT = re.compile(r"^\S+ (?:\[\d+/\d+\] )?(?:\(Optional\) )?(?:Built|Building) (\S+)", re.MULTILINE)
MATHLIB = "https://github.com/leanprover-community/mathlib4"


class Check:
    def __init__(self, zan, lean, work):
        self.zan, self.lean = pathlib.Path(zan).resolve(), lean
        self.work = pathlib.Path(work).resolve()
        self.work.mkdir(parents=True, exist_ok=True)
        self.env = {k: v for k, v in os.environ.items() if not k.startswith(("ZAN_", "ELAN_", "LEAN_", "LAKE_"))}
        # The store and the settings of a new user.
        for name in ("HOME", "CACHE_DIR", "CONFIG_DIR"):
            self.env[f"ZAN_{name}"] = str(self.work / name.lower())

    def run(self, args, cwd, code=0):
        """Run a command, which must end with `code`. Gives its output."""
        shown = " ".join([pathlib.Path(args[0]).stem, *args[1:]])
        print(f"\n$ {shown}", flush=True)
        done = subprocess.run(
            [str(a) for a in args], cwd=cwd, env=self.env, check=False, stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
        )
        text = done.stdout.decode(errors="replace").replace("\r\n", "\n")
        print(text, end="", flush=True)
        if done.returncode != code:
            sys.exit(f"FAIL: `{shown}` ended with {done.returncode}, not {code}")
        return text

    def built(self, project, code=0):
        """Build the project, and give the targets that were compiled."""
        return set(BUILT.findall(self.run([self.zan, "build"], project, code)))

    def nothing_to_do(self, project):
        lake = self.run([self.zan, "toolchain", "which", "lake"], project).strip().splitlines()[-1]
        self.run([lake, "build", "--no-build"], project)

    def uses_lean(self, project):
        chosen = (project / "lean-toolchain").read_text().strip()
        self.must(chosen == f"leanprover/lean4:{self.lean}", f"the project uses {chosen}")

    @staticmethod
    def must(holds, what):
        if not holds:
            sys.exit(f"FAIL: {what}")

    def small(self):
        self.run([self.zan, "new", "hello", "--toolchain", self.lean], self.work)
        project = self.work / "hello"
        self.uses_lean(project)
        self.must(self.built(project), "the first build compiled nothing")
        out = self.run([self.zan, "run", "hello"], project)
        self.must("Hello, world!" in out.splitlines(), "the program does not say hello")
        self.must(not self.built(project), "the second build compiled something")
        self.nothing_to_do(project)

        file = project / "Hello" / "Basic.lean"
        good = file.read_text()
        file.write_text(good + "\ntheorem two : 1 + 1 = 2 := rfl\n")
        self.must("Hello.Basic" in self.built(project), "the build missed a change")
        self.nothing_to_do(project)
        file.write_text(good + "\ntheorem two : 1 + 1 = 3 := rfl\n")
        self.built(project, 1)
        file.write_text(good)
        self.built(project)
        self.nothing_to_do(project)

    def mathlib(self):
        """The same with Mathlib. False if Mathlib has no such tag yet."""
        tags = self.run(["git", "ls-remote", "--tags", MATHLIB, f"refs/tags/{self.lean}"], self.work)
        if not tags.strip():
            return False
        self.run([self.zan, "new", "proofs", f"--mathlib={self.lean}"], self.work)
        project = self.work / "proofs"
        self.uses_lean(project)
        file = project / "Proofs" / "Basic.lean"
        self.must(file.is_file(), "the project has no Proofs/Basic.lean")
        file.write_text("import Mathlib.Order.Basic\n\ntheorem same {a : Type} [PartialOrder a] (x : a) : x ≤ x := le_refl x\n", encoding="utf-8")
        for again in (False, True):
            built = self.built(project)
            self.must(again or "Proofs.Basic" in built, "the build missed the new file")
            wrong = sorted(t for t in built if not t.startswith("Proofs"))
            self.must(not wrong, f"these came from no cache: {wrong[:20]}")
        self.must(not built, "the second build compiled something")
        self.nothing_to_do(project)
        return True


def main():
    zan, lean, work = sys.argv[1:]
    if hasattr(sys.stdout, "reconfigure"):
        sys.stdout.reconfigure(encoding="utf-8")
    check = Check(zan, lean, work)
    version = check.run([check.zan, "--version"], check.work).strip()
    check.small()
    mathlib = "works" if check.mathlib() else "has no tag for it yet"
    line = f"Lean {lean} with {version} on {sys.platform}: works. Mathlib {mathlib}."
    print(f"\n{line}")
    if summary := os.environ.get("GITHUB_STEP_SUMMARY"):
        with open(summary, "a", encoding="utf-8") as file:
            file.write(f"{line}\n")


if __name__ == "__main__":
    main()
