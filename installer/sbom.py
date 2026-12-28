#!/usr/bin/env python3
"""Write the list of the crates in the zan program, for security scanners.

    python3 installer/sbom.py zan.cdx.json

The file has the CycloneDX format. It has each crate that zan links on one of
the release targets, with its version, its license and its checksum. A crate
that is not in the program of each target has the property `zan:targets`.

The same commit always gives the same file.
"""

import datetime
import importlib.util
import json
import subprocess
import sys
import urllib.parse
import uuid
import zlib
from pathlib import Path

HERE = Path(__file__).resolve().parent


def licenses():
    """The module `third-party-licenses.py`, which finds the linked crates."""
    spec = importlib.util.spec_from_file_location("licenses", HERE / "third-party-licenses.py")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def purl(package):
    # A version can have a `+`, which must be `%2B` here.
    version = urllib.parse.quote(package["version"], safe="")
    return f"pkg:cargo/{package['name']}@{version}"


def component(package, sums):
    """The entry of one crate."""
    entry = {
        "type": "library",
        "bom-ref": purl(package),
        "name": package["name"],
        "version": package["version"],
        "purl": purl(package),
    }
    if package["description"]:
        entry["description"] = " ".join(package["description"].split())
    if package["license"]:
        # Old crates write "MIT/Apache-2.0", which is not in the SPDX format.
        expression = " OR ".join(part.strip() for part in package["license"].split("/"))
        entry["licenses"] = [{"expression": expression}]
    checksum = sums.get((package["name"], package["version"]))
    if checksum:
        entry["hashes"] = [{"alg": "SHA-256", "content": checksum}]
    if package["repository"]:
        entry["externalReferences"] = [{"type": "vcs", "url": package["repository"]}]
    return entry


def embedded(target):
    """The list that `build.py` puts in the program for `target`. It has the
    format of `cargo auditable`, which scanners read from the section
    `.dep-v0`."""
    names = licenses()
    packages, edges = names.closure(names.metadata(target))
    order = sorted(packages, key=lambda i: (packages[i]["name"], packages[i]["version"]))
    place = {i: n for n, i in enumerate(order)}
    entries = []
    for i in order:
        package = packages[i]
        entry = {
            "name": package["name"],
            "version": package["version"],
            "source": "local" if package["source"] is None else "crates.io",
        }
        if edges[i]:
            entry["dependencies"] = sorted(place[d] for d in set(edges[i]))
        if entry["name"] == "zan" and entry["source"] == "local":
            entry["root"] = True
        entries.append(entry)
    data = json.dumps({"packages": entries, "format": 2}, separators=(",", ":"))
    return zlib.compress(data.encode(), 9)


def main():
    if len(sys.argv) != 2:
        sys.exit(__doc__)
    # Here, because the Python of Ubuntu 22.04 does not have it and build.py
    # uses this file there.
    import tomllib

    names = licenses()
    lock = tomllib.loads((HERE.parent / "Cargo.lock").read_text(encoding="utf-8"))
    sums = {(p["name"], p["version"]): p.get("checksum") for p in lock["package"]}

    packages, targets, edges = {}, {}, {}
    for target in names.TARGETS:
        linked, deps = names.closure(names.metadata(target))
        for i, package in linked.items():
            packages[i] = package
            targets.setdefault(i, []).append(target)
            edges.setdefault(i, set()).update(deps[i])

    root = next(i for i, p in packages.items() if p["name"] == "zan" and p["source"] is None)
    order = sorted(packages, key=lambda i: (packages[i]["name"], packages[i]["version"]))
    components = []
    for i in order:
        entry = component(packages[i], sums)
        if len(targets[i]) < len(names.TARGETS):
            entry["properties"] = [{"name": "zan:targets", "value": " ".join(targets[i])}]
        if i == root:
            program = entry | {"type": "application"}
        else:
            components.append(entry)

    command = ["git", "-C", str(HERE), "log", "-1", "--format=%ct"]
    when = int(subprocess.run(command, check=True, stdout=subprocess.PIPE).stdout)
    timestamp = datetime.datetime.fromtimestamp(when, datetime.timezone.utc)
    bom = {
        "$schema": "http://cyclonedx.org/schema/bom-1.6.schema.json",
        "bomFormat": "CycloneDX",
        "specVersion": "1.6",
        "version": 1,
        "metadata": {
            "timestamp": timestamp.strftime("%Y-%m-%dT%H:%M:%SZ"),
            "component": program,
        },
        "components": components,
        "dependencies": [
            {"ref": purl(packages[i]), "dependsOn": sorted(purl(packages[d]) for d in edges[i])}
            for i in order
        ],
    }
    # GitHub refuses to sign a list without a serial number. This one comes from
    # the content, so it is always the same for the same commit.
    serial = uuid.uuid5(uuid.NAMESPACE_URL, json.dumps(bom, sort_keys=True))
    bom["serialNumber"] = serial.urn
    Path(sys.argv[1]).write_text(json.dumps(bom, indent=1) + "\n", encoding="utf-8")
    print(f"{sys.argv[1]}: {len(components)} crates")


if __name__ == "__main__":
    main()
