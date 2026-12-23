"""Estimate: zan plans the files that Lake checks out first; Lake gets the unmoved project."""
import json, os, pathlib, re, shutil, subprocess, sys, types, argparse
src = pathlib.Path(sys.argv[1]).read_text()
run = types.ModuleType("run"); exec(compile(src, "run.py", "exec"), run.__dict__)
SEEDS = [int(s) for s in sys.argv[2].split(",")]
top = pathlib.Path(sys.argv[3]); zan = sys.argv[4]
notes = []

def move(world):
    f = world.project / "lake-manifest.json"
    if not f.exists(): return
    try: data = json.loads(f.read_text())
    except ValueError: return
    for p in data.get("packages", []):
        at = world.project / ".lake/packages" / p["name"]
        if p.get("type") != "git" or not (at / ".git").exists(): continue
        git = lambda *a: subprocess.run(["git", *a], cwd=at, env=world.env(None), capture_output=True, text=True)
        if git("rev-parse", "HEAD").stdout.strip() == p["rev"]: continue
        dirty = git("status", "--porcelain").stdout.strip()
        r = git("checkout", "-q", "--detach", p["rev"], "--")
        notes.append(f"{p['name']}{' dirty' if dirty else ''}: {'ok' if r.returncode == 0 else r.stderr.strip()[:200]}")

def swapped(world, f):
    hold = world.top / "hold"
    shutil.rmtree(hold, ignore_errors=True)
    os.rename(world.live, hold); run.copy(hold, world.live)
    try:
        move(world); return f()
    finally:
        shutil.rmtree(world.live); os.rename(hold, world.live)

plan0, graph0 = run.World.plan, run.Editor.graph
def plan(self, *a, **k):
    return swapped(self, lambda: plan0(self, *a, **k)) if sys._getframe(1).f_code.co_name in ("script", "index") else plan0(self, *a, **k)
def graph(self, *a, **k):
    return swapped(self.w, lambda: graph0(self, *a, **k)) if sys._getframe(1).f_code.co_name == "script" else graph0(self, *a, **k)
run.World.plan, run.Editor.graph = plan, graph
args = argparse.Namespace(corpus="multi", zan=zan, work=str(top / "w"), out=str(top / "o"), lean="v4.37.1", second="v4.36.0", batteries="v4.37.0")
world = run.World(args); world.make()
out = top / "o"; out.mkdir(exist_ok=True)
with open(out / "moved.jsonl", "w") as lines:
    for seed in SEEDS:
        notes.clear()
        r = run.script(world, seed, None, out / "logs" / str(seed)); r["notes"] = sorted(set(notes))
        lines.write(json.dumps(r) + "\n"); lines.flush()
        print(seed, r["project"]["no-build"], len(r["faults"]), r["notes"], flush=True)
print("finished")
