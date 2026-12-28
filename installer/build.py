#!/usr/bin/env python3
"""Build the archive of a release for one target.

    python3 installer/build.py x86_64-unknown-linux-musl dist

This writes `zan-TARGET.tar.gz` (`.zip` for Windows) and its checksum file to
`dist`. The release workflow uses this script, so you can build the same
archive yourself. The file THIRD_PARTY_LICENSES.txt must exist, see
`installer/third-party-licenses.py`.

The program has no trace of the directory in which it was built, and the time
of all files in the archive is the time of the commit. A second build of a
Linux target gives the same bytes if the C compiler and the linker are the
same too. The runners in release.yml say which Ubuntu that is.
"""

import gzip
import hashlib
import io
import os
import subprocess
import sys
import tarfile
import time
import zipfile
from pathlib import Path

import sbom

ROOT = Path(__file__).resolve().parent.parent
FILES = ["README.md", "LICENSE", "THIRD_PARTY_LICENSES.txt", "CHANGELOG.md"]


def environment(target, crates):
    """The environment of the build. It takes the directories of this machine
    out of the program. `crates` is the file with the list of the crates."""
    cargo = Path(os.environ.get("CARGO_HOME") or Path.home() / ".cargo").resolve()
    maps = [f"{ROOT}=/zan", f"{cargo}=/cargo"]
    env = dict(os.environ)
    env.pop("RUSTFLAGS", None)
    flags = [f"--remap-path-prefix={m}" for m in maps] + ["--cfg=zan_crate_list"]
    env["CARGO_ENCODED_RUSTFLAGS"] = "\x1f".join(flags)
    env["ZAN_CRATE_LIST"] = str(crates)
    if not target.endswith("msvc"):
        env["CFLAGS"] = " ".join(f"-ffile-prefix-map={m}" for m in maps)
    env["SOURCE_DATE_EPOCH"] = str(commit_time())
    return env


def commit_time():
    command = ["git", "-C", str(ROOT), "log", "-1", "--format=%ct"]
    return int(subprocess.run(command, check=True, stdout=subprocess.PIPE).stdout)


def build(target):
    crates = ROOT / "target" / target / "crates.zlib"
    crates.parent.mkdir(parents=True, exist_ok=True)
    crates.write_bytes(sbom.embedded(target))
    command = ["cargo", "build", "--release", "--locked", "--target", target, "-p", "zan"]
    command += ["--target-dir", str(ROOT / "target")]
    subprocess.run(command, check=True, cwd=ROOT, env=environment(target, crates))
    name = "zan.exe" if "windows" in target else "zan"
    program = ROOT / "target" / target / "release" / name
    if crates.read_bytes() not in program.read_bytes():
        sys.exit(f"{program} does not have the list of its crates")
    return program


def tar(name, files, when):
    """A `.tar.gz` with `files` in the directory `name`."""
    data = io.BytesIO()
    with tarfile.open(fileobj=data, mode="w", format=tarfile.USTAR_FORMAT) as archive:
        top = tarfile.TarInfo(name)
        top.type, top.mode, top.mtime = tarfile.DIRTYPE, 0o755, when
        archive.addfile(top)
        for file, content, mode in files:
            entry = tarfile.TarInfo(f"{name}/{file}")
            entry.size, entry.mode, entry.mtime = len(content), mode, when
            archive.addfile(entry, io.BytesIO(content))
    return gzip.compress(data.getvalue(), mtime=when)


def zipped(name, files, when):
    """A `.zip` with `files` in the directory `name`."""
    data = io.BytesIO()
    with zipfile.ZipFile(data, "w", zipfile.ZIP_DEFLATED) as archive:
        for file, content, mode in files:
            entry = zipfile.ZipInfo(f"{name}/{file}", time.gmtime(when)[:6])
            entry.compress_type = zipfile.ZIP_DEFLATED
            entry.external_attr = mode << 16
            archive.writestr(entry, content)
    return data.getvalue()


def main():
    if len(sys.argv) != 3:
        sys.exit(__doc__)
    target, out = sys.argv[1], Path(sys.argv[2])
    program = build(target)
    files = [(file, (ROOT / file).read_bytes(), 0o644) for file in FILES]
    files.append((program.name, program.read_bytes(), 0o755))
    name, when = f"zan-{target}", commit_time()
    if "windows" in target:
        archive, data = f"{name}.zip", zipped(name, files, when)
    else:
        archive, data = f"{name}.tar.gz", tar(name, files, when)
    out.mkdir(parents=True, exist_ok=True)
    (out / archive).write_bytes(data)
    line = f"{hashlib.sha256(data).hexdigest()}  {archive}\n"
    # No CRLF on Windows: `sha256sum --check` must read the line.
    (out / f"{archive}.sha256").write_bytes(line.encode())
    print(line, end="")


main()
