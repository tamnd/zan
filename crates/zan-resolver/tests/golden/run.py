"""Run one `lake update` and record its inputs and outputs as JSON.

Usage: run.py LAKE TOOLCHAIN WORK OUT [--reservoir FILE] [--env K=V]... -- ARGS...

WORK holds one directory per Git package and the directory `root`, the
workspace. The record holds every commit of every package, the workspace
files, the refs, and what `lake update ARGS` printed and wrote.
"""

import http.server
import json
import os
import subprocess
import sys
import threading


def git(repo, *args):
    return subprocess.run(
        ["git", "-C", repo, *args], check=True, capture_output=True
    ).stdout


def text(data):
    return data.decode("utf-8")


def dump_repo(repo):
    refs = []
    out = text(git(repo, "for-each-ref", "--format=%(refname) %(objectname) %(*objectname)"))
    for line in out.splitlines():
        parts = line.split(" ")
        refs.append({"name": parts[0], "oid": parts[1], "peeled": parts[2] or None})
    head = subprocess.run(
        ["git", "-C", repo, "symbolic-ref", "-q", "HEAD"], capture_output=True
    ).stdout.decode().strip() or None
    commits = {}
    for sha in text(git(repo, "rev-list", "--all")).split():
        files = {}
        names = git(repo, "ls-tree", "-r", "-z", "--name-only", sha).split(b"\0")
        for name in names:
            if name:
                files[text(name)] = text(git(repo, "show", f"{sha}:{text(name)}"))
        commits[sha] = files
    return {"head": head, "refs": refs, "commits": commits}


def dump_tree(top):
    files = {}
    for dirpath, dirnames, filenames in os.walk(top):
        dirnames[:] = sorted(d for d in dirnames if d not in (".lake", ".git"))
        for name in sorted(filenames):
            path = os.path.join(dirpath, name)
            with open(path, "rb") as f:
                files[os.path.relpath(path, top)] = text(f.read())
    return files


def clones(root):
    found = {}
    pkgs = os.path.join(root, ".lake", "packages")
    if os.path.isdir(pkgs):
        for name in sorted(os.listdir(pkgs)):
            path = os.path.join(pkgs, name)
            if os.path.isdir(os.path.join(path, ".git")):
                head = subprocess.run(
                    ["git", "-C", path, "rev-parse", "--verify", "-q", "HEAD"],
                    capture_output=True,
                )
                found[name] = text(head.stdout).strip() or None
            else:
                found[name] = None
    return found


def read(path):
    try:
        with open(path, "rb") as f:
            return text(f.read())
    except FileNotFoundError:
        return None


def serve(answers):
    class Handler(http.server.BaseHTTPRequestHandler):
        def do_GET(self):
            key = self.path.split("/v1/packages/", 1)[-1]
            body = answers.get(key)
            if body is None:
                body = {"error": {"status": 404, "message": "not found"}}
            data = json.dumps(body).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)

        def log_message(self, *args):
            pass

    server = http.server.HTTPServer(("127.0.0.1", 0), Handler)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    return server


def main():
    args = sys.argv[1:]
    split = args.index("--")
    head, lake_args = args[:split], args[split + 1 :]
    lake, toolchain, work, out = head[:4]
    rest = head[4:]
    extra = {}
    reservoir = None
    while rest:
        flag, value = rest[0], rest[1]
        rest = rest[2:]
        if flag == "--env":
            key, val = value.split("=", 1)
            extra[key] = val
        elif flag == "--reservoir":
            with open(value) as f:
                reservoir = json.load(f)
    root = os.path.join(work, "root")
    record = {
        "lake": toolchain,
        "args": lake_args,
        "env": extra,
        "work": work,
        "repos": {},
        "reservoir": reservoir,
    }
    for name in sorted(os.listdir(work)):
        path = os.path.join(work, name)
        if name != "root" and os.path.isdir(os.path.join(path, ".git")):
            record["repos"][f"file://{path}"] = dump_repo(path)
    record["root"] = {"files": dump_tree(root), "clones": clones(root)}
    env = {
        "PATH": os.environ["PATH"],
        "HOME": os.environ["HOME"],
        "LANG": "C.UTF-8",
        "GIT_CONFIG_GLOBAL": "/dev/null",
        "GIT_CONFIG_NOSYSTEM": "1",
        "RESERVOIR_API_URL": "http://127.0.0.1:9/v1",
    }
    server = None
    if reservoir is not None:
        server = serve(reservoir)
        env["RESERVOIR_API_URL"] = f"http://127.0.0.1:{server.server_port}/v1"
    env.update(extra)
    proc = subprocess.run(
        [lake, "update", *lake_args], cwd=root, env=env, capture_output=True
    )
    if server is not None:
        server.shutdown()
    record["result"] = {
        "exit": proc.returncode,
        "stdout": text(proc.stdout),
        "stderr": text(proc.stderr),
        "manifest": read(os.path.join(root, "lake-manifest.json")),
        "toolchain": read(os.path.join(root, "lean-toolchain")),
        "clones": clones(root),
    }
    with open(out, "w") as f:
        json.dump(record, f, indent=1, sort_keys=True)
        f.write("\n")
    print(f"{os.path.basename(out)}: exit {proc.returncode}")


main()
