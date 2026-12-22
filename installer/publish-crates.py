#!/usr/bin/env python3
"""Publish the crates of zan to crates.io, each one after its dependencies.

It skips a crate that has this version on crates.io, so you can run it again.
crates.io lets a user add 5 new crates, and then one each 10 minutes, so the
first release takes more than two hours. cargo reads CARGO_REGISTRY_TOKEN.

The script first checks that crates.io knows the token, so a bad token stops
it at once with a clear message. `--check-token` only does this check. The
check never prints the token.
"""

import json
import os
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


USER_AGENT = "zan-publish-crates (https://github.com/tamnd/zan)"

# crates.io answers /api/v1/me only to the website. For an API token that it
# knows, it gives 403 with this message. For a token that it does not know,
# it gives 403 with "authentication failed". See authenticate_via_token and
# AuthRejection::CookieRequired in src/auth.rs of crates.io.
KNOWN_TOKEN = "this action can only be performed on the crates.io website"


def check_token():
    """Exit with a message if crates.io does not know CARGO_REGISTRY_TOKEN."""
    token = os.environ.get("CARGO_REGISTRY_TOKEN", "").strip()
    if not token:
        sys.exit("CARGO_REGISTRY_TOKEN is empty. Add the secret to the environment `release`.")
    request = urllib.request.Request(
        "https://crates.io/api/v1/me",
        headers={"Authorization": token, "User-Agent": USER_AGENT, "Accept": "application/json"},
    )
    try:
        with urllib.request.urlopen(request, timeout=30) as reply:
            status, body = reply.status, reply.read()
    except urllib.error.HTTPError as error:
        status, body = error.code, error.read()
    except (urllib.error.URLError, OSError) as error:
        sys.exit(f"cannot check CARGO_REGISTRY_TOKEN: crates.io does not answer: {error}")
    try:
        details = [e.get("detail", "") for e in json.loads(body).get("errors", [])]
    except (ValueError, AttributeError):
        details = []
    if status == 200 or (status == 403 and KNOWN_TOKEN in details):
        print("CARGO_REGISTRY_TOKEN: crates.io knows the token", flush=True)
        return
    # A token in an old format gives 401.
    if status == 401 or (status == 403 and "authentication failed" in details):
        sys.exit(
            "CARGO_REGISTRY_TOKEN is not valid: crates.io does not know it. It can be expired or "
            "revoked. Make a new token at https://crates.io/settings/tokens with the scopes "
            "publish-new and publish-update, and put it in the secret of the environment `release`."
        )
    shown = "; ".join(details) if details else f"HTTP {status}"
    sys.exit(f"cannot check CARGO_REGISTRY_TOKEN: crates.io says: {shown}")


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
    if "--check-token" in sys.argv:
        check_token()
        return
    metadata = json.loads(run("cargo", "metadata", "--no-deps", "--format-version", "1"))
    packages = in_order([p for p in metadata["packages"] if p["publish"] is None])
    if "--list" in sys.argv:
        print("\n".join(p["name"] for p in packages))
        return
    check_token()
    for package in packages:
        if is_published(package["name"], package["version"]):
            print(f"{package['name']} {package['version']}: on crates.io already", flush=True)
        else:
            publish(package["name"], package["version"])


if __name__ == "__main__":
    main()
