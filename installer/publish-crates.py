#!/usr/bin/env python3
"""Publish the crates of zan to crates.io, each one after its dependencies.

It skips a crate that has this version on crates.io, so you can run it again.
crates.io lets a user add 5 new crates, and then one each 10 minutes, so the
first release takes more than two hours. cargo reads CARGO_REGISTRY_TOKEN.
"""

import json
import subprocess
import sys
import time
import urllib.error
import urllib.request


def run(*args):
    return subprocess.run(args, check=True, capture_output=True, text=True).stdout


def is_published(name, version):
    prefix = f"{name[:2]}/{name[2:4]}" if len(name) > 3 else f"3/{name[0]}"
    try:
        with urllib.request.urlopen(f"https://index.crates.io/{prefix}/{name}", timeout=30) as reply:
            lines = reply.read().decode().splitlines()
    except urllib.error.HTTPError as error:
        if error.code == 404:
            return False
        raise
    return any(json.loads(line)["vers"] == version for line in lines)


def in_order(packages):
    """The packages with each one after its dependencies in the workspace."""
    names = {p["name"]: p for p in packages}
    done = []

    def visit(name):
        if name in done:
            return
        for dep in names[name]["dependencies"]:
            if dep["name"] in names and dep["name"] != name:
                visit(dep["name"])
        done.append(name)

    for name in sorted(names):
        visit(name)
    return [names[name] for name in done]


def publish(name, version):
    for _ in range(60):
        result = subprocess.run(
            ["cargo", "publish", "-p", name, "--locked", "--no-verify"], capture_output=True, text=True
        )
        if result.returncode == 0 or is_published(name, version):
            print(f"{name} {version}: published", flush=True)
            return
        if "429" not in result.stderr:
            sys.exit(f"{name}: {result.stderr}")
        print(f"{name}: crates.io asks us to wait", flush=True)
        time.sleep(120)
    sys.exit(f"{name}: crates.io did not accept the crate in two hours")


def main():
    metadata = json.loads(run("cargo", "metadata", "--no-deps", "--format-version", "1"))
    packages = in_order([p for p in metadata["packages"] if p["publish"] is None])
    if "--list" in sys.argv:
        print("\n".join(p["name"] for p in packages))
        return
    for package in packages:
        if is_published(package["name"], package["version"]):
            print(f"{package['name']} {package['version']}: on crates.io already", flush=True)
        else:
            publish(package["name"], package["version"])


if __name__ == "__main__":
    main()
