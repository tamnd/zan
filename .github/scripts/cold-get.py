"""Time a cold `cache get` of Mathlib (spec 13, S7), with zan and with Lake.

Each run copies the project without the build folders that the cache fills,
and gives the tool an empty folder for the `.ltar` files
(`MATHLIB_CACHE_DIR`). Then it runs `zan cache get --json` or, for Lake,
`lake exe cache get` of elan, and reads:

- wall time, and user and sys CPU of the tool and every process it waited for;
- the CPU of the processes that are not `leantar`, and so the CPU of `leantar`;
- the peak RSS of the process tree, from samples of /proc every 50 ms;
- the bytes that the disk wrote, from /proc/diskstats, and the bytes of the
  files that the run made;
- for zan, when it had the hashes, when the last download ended and when the
  last `leantar` ended, from the JSON events;
- the files in the build folders at the end, compared with the first zan run.

The zan and Lake runs alternate: zan, Lake, zan, Lake. Lake builds the
`cache` program of Mathlib the first time. A user pays that only once, so
before each measured Lake run the script builds it with `lake exe cache`
(no arguments, which prints the help) and gives its time in its own column.
One more Lake run starts without the program, so its time includes the build.

A "network" run downloads from the cache server. A "mirror" run of zan
downloads the same files from a local web server, so the difference between
the two is the cost of the network. zan uses only HTTPS, so the mirror uses a
certificate from a CA that the script makes, and zan gets the CA in
`ZAN_CA_BUNDLE`. This needs `openssl`.

Linux only. Usage:

    python3 -I cold-get.py --zan ZAN --project DIR --ltars DIR \
        [--elan-bin DIR] [--runs 5] [--mirror-runs 1] [--drop-caches] [--out cold.json]

`--ltars` is a folder that holds the `.ltar` files of the project already.
The mirror serves them, and the network check picks names from it. Without
`--elan-bin` there are no Lake runs. The script writes a Markdown report to
stdout.
"""

import argparse
import json
import os
import resource
import shutil
import socket
import subprocess
import sys
import tempfile
import threading
import time

TICK = os.sysconf("SC_CLK_TCK")
PAGE = os.sysconf("SC_PAGE_SIZE")
CACHE_SERVER = "https://cache.mathlib.org/mathlib4-master/f"
MIN_FREE = 12 << 30
EXAMPLES = 10


def log(message):
    print(message, file=sys.stderr, flush=True)


def load():
    with open("/proc/loadavg") as f:
        return float(f.read().split()[0])


def proc_stat(pid):
    """(utime + stime, rss bytes, name) of `pid`."""
    with open(f"/proc/{pid}/stat") as f:
        text = f.read()
    name = text[text.index("(") + 1 : text.rindex(")")]
    fields = text[text.rindex(")") + 2 :].split()
    # fields[0] is field 3 (state) of proc(5).
    own = (int(fields[11]) + int(fields[12])) / TICK
    rss = int(fields[21]) * PAGE
    return own, rss, name


def tree(root):
    """`root` and all its child processes, from /proc/<pid>/task/*/children.

    This reads only the tree, not all of /proc, so that the samples cost
    little CPU on a host with many processes.
    """
    pids = []
    stack = [root]
    while stack:
        pid = stack.pop()
        pids.append(pid)
        try:
            tasks = os.listdir(f"/proc/{pid}/task")
        except OSError:
            continue
        for task in tasks:
            try:
                with open(f"/proc/{pid}/task/{task}/children") as f:
                    stack.extend(int(child) for child in f.read().split())
            except OSError:
                pass
    return pids


def is_leantar(name):
    # Linux cuts the name to 15 bytes, and a downloaded leantar can have its
    # version in the name.
    return name.startswith("leantar")


class Sampler(threading.Thread):
    """Samples the process tree of `pid` until `stop` is set."""

    def __init__(self, pid):
        super().__init__(daemon=True)
        self.pid = pid
        self.stop = threading.Event()
        self.peak_rss = 0
        self.peak_single = 0
        # The last CPU seen for each process that is not a leantar.
        self.other_cpu = {}
        self.most_leantar = 0
        self.leantar_seen = set()

    def run(self):
        while not self.stop.is_set():
            rss = 0
            leantar = 0
            for pid in tree(self.pid):
                try:
                    own, size, name = proc_stat(pid)
                except (OSError, ValueError, IndexError):
                    continue
                rss += size
                self.peak_single = max(self.peak_single, size)
                if is_leantar(name):
                    leantar += 1
                    self.leantar_seen.add(pid)
                else:
                    self.other_cpu[pid] = (name, own)
            self.peak_rss = max(self.peak_rss, rss)
            self.most_leantar = max(self.most_leantar, leantar)
            self.stop.wait(0.05)

    def other_by_name(self):
        names = {}
        for name, own in self.other_cpu.values():
            names[name] = round(names.get(name, 0) + own, 2)
        return names


def device_of(path):
    st = os.stat(path)
    return os.major(st.st_dev), os.minor(st.st_dev)


def sectors_written(device):
    """Sectors written to `device`, or None if /proc/diskstats has no line."""
    with open("/proc/diskstats") as f:
        for line in f:
            p = line.split()
            if (int(p[0]), int(p[1])) == device:
                return int(p[9])
    return None


def build_dirs(project):
    """The folders that `cache get` fills."""
    dirs = [os.path.join(project, ".lake", "build")]
    packages = os.path.join(project, ".lake", "packages")
    if os.path.isdir(packages):
        for name in sorted(os.listdir(packages)):
            dirs.append(os.path.join(packages, name, ".lake", "build"))
    return [d for d in dirs if os.path.isdir(d)]


def listing(top_dirs, base):
    """{path relative to `base`: size} of the files under `top_dirs`."""
    files = {}
    for top in top_dirs:
        for root, _, names in os.walk(top):
            for name in names:
                path = os.path.join(root, name)
                try:
                    files[os.path.relpath(path, base)] = os.lstat(path).st_size
                except OSError:
                    pass
    return files


def compare(reference, files):
    """How the files of a run differ from the files of the reference run."""
    only_here = sorted(set(files) - set(reference))
    missing = sorted(set(reference) - set(files))
    other_size = sorted(p for p in set(files) & set(reference) if files[p] != reference[p])
    return {
        "only_here": len(only_here),
        "only_here_mb": round(sum(files[p] for p in only_here) / 1e6, 1),
        "missing": len(missing),
        "other_size": len(other_size),
        "examples_only_here": only_here[:EXAMPLES],
        "examples_missing": missing[:EXAMPLES],
        "examples_other_size": other_size[:EXAMPLES],
    }


def copy_project(src, dst):
    """Copy the project without the files that `cache get` makes."""
    subprocess.run(
        [
            "rsync", "-a",
            "--exclude=/.lake/build/",
            "--exclude=/.lake/packages/*/.lake/build/",
            "--exclude=/.lake/zan/mathlib-cache-v1",
            src.rstrip("/") + "/", dst,
        ],
        check=True,
    )


def drop_caches():
    subprocess.run(["sudo", "sh", "-c", "sync; echo 3 > /proc/sys/vm/drop_caches"], check=True)


def free_port():
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def make_certificate(folder):
    """Make a CA and a certificate for 127.0.0.1 that it signs.

    rustls does not accept a CA certificate as the certificate of a server,
    so there are two. Gives the CA file, the certificate and its key.
    """
    ca_key, ca = os.path.join(folder, "ca.key"), os.path.join(folder, "ca.pem")
    key, csr = os.path.join(folder, "key.pem"), os.path.join(folder, "server.csr")
    cert, ext = os.path.join(folder, "cert.pem"), os.path.join(folder, "server.ext")
    with open(ext, "w") as f:
        f.write("basicConstraints = critical, CA:FALSE\n"
                "extendedKeyUsage = serverAuth\n"
                "subjectAltName = IP:127.0.0.1\n")
    new_key = ["-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:prime256v1", "-nodes"]
    for command in (
        ["openssl", "req", "-x509", *new_key, "-keyout", ca_key, "-out", ca, "-days", "2",
         "-subj", "/CN=cold-get mirror CA",
         "-addext", "basicConstraints = critical, CA:TRUE",
         "-addext", "keyUsage = critical, keyCertSign"],
        ["openssl", "req", *new_key, "-keyout", key, "-out", csr, "-subj", "/CN=127.0.0.1"],
        ["openssl", "x509", "-req", "-in", csr, "-CA", ca, "-CAkey", ca_key, "-CAcreateserial",
         "-out", cert, "-days", "2", "-extfile", ext],
    ):
        subprocess.run(command, check=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    return ca, cert, key


# The web server of Python, with TLS. `python -m http.server` has no TLS.
PYTHON_SERVER = """
import functools, http.server, ssl, sys
root, port, cert, key = sys.argv[1], int(sys.argv[2]), sys.argv[3], sys.argv[4]
handler = functools.partial(http.server.SimpleHTTPRequestHandler, directory=root)
server = http.server.ThreadingHTTPServer(("127.0.0.1", port), handler)
context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
context.load_cert_chain(cert, key)
server.socket = context.wrap_socket(server.socket, server_side=True)
server.serve_forever()
"""


def start_mirror(ltars, work):
    """Serve the `.ltar` files of `ltars` at https://127.0.0.1:<port>/f/.

    Uses nginx if the host has it, else the web server of Python. Gives the
    URL, the name of the server, the CA file for zan and a function that
    stops the server.
    """
    ca, cert, key = make_certificate(work)
    root = os.path.join(work, "mirror")
    files = os.path.join(root, "f")
    os.makedirs(files)
    for name in os.listdir(ltars):
        if name.endswith(".ltar"):
            src, dst = os.path.join(ltars, name), os.path.join(files, name)
            try:
                os.link(src, dst)
            except OSError:
                shutil.copyfile(src, dst)
    port = free_port()
    nginx = shutil.which("nginx")
    if nginx:
        prefix = os.path.join(work, "nginx")
        os.makedirs(os.path.join(prefix, "tmp"))
        conf = os.path.join(prefix, "nginx.conf")
        tmp = os.path.join(prefix, "tmp")
        error_log = os.path.join(prefix, "error.log")
        with open(conf, "w") as f:
            f.write(
                f"worker_processes 2;\npid {prefix}/nginx.pid;\nerror_log {error_log};\n"
                "events { worker_connections 4096; }\n"
                "http {\n access_log off;\n sendfile on;\n keepalive_requests 100000;\n"
                f" client_body_temp_path {tmp}; proxy_temp_path {tmp}; fastcgi_temp_path {tmp};\n"
                f" uwsgi_temp_path {tmp}; scgi_temp_path {tmp};\n"
                f" server {{ listen 127.0.0.1:{port} ssl http2; root {root};\n"
                f"  ssl_certificate {cert}; ssl_certificate_key {key}; }}\n}}\n"
            )
        command = [nginx, "-p", prefix, "-c", conf, "-e", error_log]
        if subprocess.run(command).returncode != 0:
            log("nginx did not start, using the web server of Python")
            nginx = None
    if nginx:

        def stop():
            subprocess.run(command + ["-s", "stop"])

        server = "nginx"
    else:
        proc = subprocess.Popen(
            [sys.executable, "-I", "-c", PYTHON_SERVER, root, str(port), cert, key],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )

        def stop():
            proc.terminate()
            proc.wait()

        server = "python http.server"
    url = f"https://127.0.0.1:{port}"
    for _ in range(100):
        try:
            with socket.create_connection(("127.0.0.1", port), timeout=1):
                break
        except OSError:
            time.sleep(0.1)
    return url, server, ca, stop


def network_check(ltars, count=2000, parallel=50):
    """Download `count` of the files from the cache server to /dev/null."""
    names = sorted(n for n in os.listdir(ltars) if n.endswith(".ltar"))
    step = max(1, len(names) // count)
    names = names[::step][:count]
    with tempfile.NamedTemporaryFile("w", suffix=".txt", delete=False) as f:
        for name in names:
            f.write(f"url = {CACHE_SERVER}/{name}\noutput = /dev/null\n")
        config = f.name
    started = time.monotonic()
    out = subprocess.run(
        ["curl", "-s", "-Z", "--parallel-max", str(parallel), "-K", config,
         "-w", "%{http_code} %{size_download}\n"],
        capture_output=True, text=True,
    ).stdout
    seconds = time.monotonic() - started
    os.unlink(config)
    ok = size = 0
    for line in out.splitlines():
        code, got = line.split()
        if code == "200":
            ok += 1
            size += int(got)
    return {
        "files": len(names), "ok": ok, "bytes": size, "seconds": round(seconds, 2),
        "mbit_per_s": round(size * 8 / 1e6 / seconds, 1), "parallel": parallel,
    }


def build_cache_program(lake, project, env):
    """Build the `cache` program of Mathlib. Gives (seconds, exit, output)."""
    started = time.monotonic()
    proc = subprocess.run([lake, "exe", "cache"], cwd=project, env=env, capture_output=True, text=True)
    return round(time.monotonic() - started, 2), proc.returncode, (proc.stdout + proc.stderr)[-4000:]


def one_run(tool, kind, args, mirror=None, build_first=False):
    """One cold `cache get`. Gives the result and the files at the end."""
    work = tempfile.mkdtemp(prefix="cold-", dir=os.environ.get("RUNNER_TEMP"))
    try:
        if shutil.disk_usage(work).free < MIN_FREE:
            raise SystemExit(f"less than {MIN_FREE >> 30} GB free, stopping")
        project = os.path.join(work, "project")
        ltar_dir = os.path.join(work, "ltar")
        os.makedirs(ltar_dir)
        copy_project(args.project, project)
        env = dict(os.environ, MATHLIB_CACHE_DIR=ltar_dir)
        env.pop("MATHLIB_CACHE_GET_URL", None)
        env.pop("ZAN_CA_BUNDLE", None)
        if tool == "zan":
            env["ZAN_NO_PROGRESS"] = "1"
            command = [args.zan, "cache", "get", "--json"]
            if mirror:
                env["MATHLIB_CACHE_GET_URL"], env["ZAN_CA_BUNDLE"] = mirror
        else:
            env["PATH"] = args.elan_bin + os.pathsep + env.get("PATH", "")
            lake = os.path.join(args.elan_bin, "lake")
            command = [lake, "exe", "cache", "get"]
        build = None
        if build_first:
            seconds, code, output = build_cache_program(lake, project, env)
            build = {"seconds": seconds, "exit": code}
            if code != 0:
                build["output"] = output
            # The build must not count as a download.
            for name in os.listdir(ltar_dir):
                path = os.path.join(ltar_dir, name)
                shutil.rmtree(path) if os.path.isdir(path) else os.unlink(path)
        if args.drop_caches:
            drop_caches()
        os.sync()
        device = device_of(work)
        written0 = sectors_written(device)
        load0 = load()
        usage0 = resource.getrusage(resource.RUSAGE_CHILDREN)
        started = time.monotonic()
        proc = subprocess.Popen(
            command, cwd=project, env=env,
            stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, start_new_session=True,
        )
        sampler = Sampler(proc.pid)
        sampler.start()
        out, err = proc.communicate()
        wall = time.monotonic() - started
        sampler.stop.set()
        sampler.join()
        usage1 = resource.getrusage(resource.RUSAGE_CHILDREN)
        os.sync()
        written1 = sectors_written(device)
        load1 = load()

        events = []
        if tool == "zan":
            for line in out.splitlines():
                try:
                    events.append(json.loads(line))
                except ValueError:
                    pass

        def last_t(kind, test=lambda e: True):
            ts = [e["t"] for e in events if e.get("type") == kind and test(e)]
            return ts[-1] / 1000 if ts else None

        hashed = [e["t"] for e in events if e.get("type") == "cache.hashed"]
        got = next((e for e in events if e.get("type") == "cache.got"), {})
        user = usage1.ru_utime - usage0.ru_utime
        sys_ = usage1.ru_stime - usage0.ru_stime
        other = sampler.other_by_name()
        files = listing(build_dirs(project), project)
        ltars = listing([ltar_dir], ltar_dir)
        ltar_names = [p for p in ltars if p.endswith(".ltar")]
        result = {
            "tool": tool,
            "kind": kind,
            "cache_program": "built before" if build_first else ("in the run" if tool == "lake" else None),
            "build": build,
            "exit": proc.returncode,
            "command": " ".join(command),
            "wall_s": round(wall, 2),
            "user_s": round(user, 2),
            "sys_s": round(sys_, 2),
            "cpu_s": round(user + sys_, 2),
            # The CPU of the processes that are not `leantar`, at their last
            # sample. The rest of the CPU is the `leantar`s.
            "other_cpu_s": round(sum(other.values()), 2),
            "other_cpu_by_name": other,
            "leantar_cpu_s": round(user + sys_ - sum(other.values()), 2),
            "leantar_processes": len(sampler.leantar_seen),
            "most_leantar_at_once": sampler.most_leantar,
            "peak_tree_rss_mb": round(sampler.peak_rss / 1e6, 1),
            "peak_single_rss_mb": round(sampler.peak_single / 1e6, 1),
            "disk_written_mb": None if written0 is None or written1 is None
            else round((written1 - written0) * 512 / 1e6, 1),
            "build_files": len(files),
            "build_mb": round(sum(files.values()) / 1e6, 1),
            "ltar_files": len(ltar_names),
            "ltar_mb": round(sum(ltars[p] for p in ltar_names) / 1e6, 1),
            "cache_dir_other": sorted(p for p in ltars if not p.endswith(".ltar"))[:EXAMPLES],
            "hashed_s": hashed[0] / 1000 if hashed else None,
            "download_done_s": last_t("cache.download.progress", lambda e: e.get("done") == e.get("total")),
            "unpack_done_s": last_t("cache.unpacked"),
            "zan_downloaded": got.get("downloaded"),
            "zan_unpacked": got.get("unpacked"),
            "zan_missing": got.get("missing"),
            "load_before": load0,
            "load_after": load1,
        }
        if proc.returncode != 0:
            # zan --json gives its errors as events on stdout.
            result["stderr"] = err[-4000:]
            result["stdout"] = out[-4000:]
        return result, files
    finally:
        shutil.rmtree(work, ignore_errors=True)


def machine():
    model = ""
    with open("/proc/cpuinfo") as f:
        for line in f:
            if line.startswith("model name"):
                model = line.split(":", 1)[1].strip()
                break
    with open("/proc/meminfo") as f:
        mem_kb = int(f.readline().split()[1])
    return {"cpu": model, "cores": os.cpu_count(), "memory_gb": round(mem_kb / 2**20, 1), "kernel": os.uname().release}


def fmt(value, unit=""):
    if value is None:
        return "-"
    if isinstance(value, float):
        return f"{value:.1f}{unit}"
    return f"{value}{unit}"


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--zan", required=True)
    parser.add_argument("--project", required=True)
    parser.add_argument("--ltars", required=True)
    parser.add_argument("--elan-bin")
    parser.add_argument("--runs", type=int, default=5)
    parser.add_argument("--mirror-runs", type=int, default=1)
    parser.add_argument("--drop-caches", action="store_true")
    parser.add_argument("--out")
    args = parser.parse_args()

    report = {"machine": machine(), "network": None, "mirror_server": None, "runs": []}
    report["zan"] = subprocess.run([args.zan, "--version"], capture_output=True, text=True).stdout.strip()
    if args.elan_bin:
        report["lake"] = subprocess.run(
            [os.path.join(args.elan_bin, "lake"), "--version"], cwd=args.project,
            env=dict(os.environ, PATH=args.elan_bin + os.pathsep + os.environ.get("PATH", "")),
            capture_output=True, text=True,
        ).stdout.strip()
    reference = None

    def record(result, files):
        nonlocal reference
        if reference is None and result["tool"] == "zan" and result["exit"] == 0:
            reference = files
            result["reference"] = True
        result["compared"] = None if reference is None else compare(reference, files)
        report["runs"].append(result)

    log("network check")
    report["network"] = network_check(args.ltars)
    for i in range(args.runs):
        log(f"network run {i + 1}, zan")
        record(*one_run("zan", "network", args))
        if args.elan_bin:
            log(f"network run {i + 1}, Lake")
            record(*one_run("lake", "network", args, build_first=True))
    if args.elan_bin and args.runs > 0:
        log("network run, Lake without the cache program")
        record(*one_run("lake", "network", args))
    if args.mirror_runs > 0:
        work = tempfile.mkdtemp(prefix="mirror-", dir=os.environ.get("RUNNER_TEMP"))
        url, server, ca, stop = start_mirror(args.ltars, work)
        report["mirror_server"] = server
        try:
            for i in range(args.mirror_runs):
                log(f"mirror run {i + 1}, zan")
                record(*one_run("zan", "mirror", args, (url, ca)))
        finally:
            stop()
            shutil.rmtree(work, ignore_errors=True)
    if args.out:
        with open(args.out, "w") as f:
            json.dump(report, f, indent=2)

    m, n = report["machine"], report["network"]
    print("## Cold Mathlib cache get (S7)")
    print()
    print(f"- machine: {m['cpu']}, {m['cores']} cores, {m['memory_gb']} GB, Linux {m['kernel']}")
    print(f"- {report['zan']}")
    if args.elan_bin:
        print(f"- Lake: `lake exe cache get` of elan, {report['lake']}")
    print(f"- network check: {n['ok']} of {n['files']} files, {n['bytes'] / 1e6:.1f} MB in {n['seconds']} s "
          f"= {n['mbit_per_s']} Mbit/s from {CACHE_SERVER}, {n['parallel']} at a time")
    if report["mirror_server"]:
        print(f"- mirror runs: the same files from {report['mirror_server']} on 127.0.0.1")
    print("- each run: a copy of the project without its build folders, an empty folder for the `.ltar` files"
          + (", the page cache dropped" if args.drop_caches else ""))
    print("- \"cache program\": the time to build the `cache` program of Mathlib before the run. "
          "\"in the run\" means that the run built it.")
    print("- \"other CPU\": the processes that are not `leantar`, such as zan, or Lake, `cache` and `curl`.")
    print("- \"files\": the build folders at the end, compared with the files of the first zan run. "
          "\"+N\" is files that only this run has, \"-N\" is files that only the zan run has.")
    print()
    print("| run | tool | from | exit | wall | cache program | hashes at | download done | unpack done "
          "| CPU (user + sys) | other CPU | leantar CPU | leantar runs, most at once | peak RSS tree "
          "| disk written | files | downloaded | load before, after |")
    print("|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|")
    for i, r in enumerate(report["runs"], 1):
        if r["build"]:
            program = f"{r['build']['seconds']:.1f} s" + ("" if r["build"]["exit"] == 0 else f" (exit {r['build']['exit']})")
        else:
            program = r["cache_program"] or "-"
        c = r["compared"]
        if r.get("reference"):
            compared = "the reference"
        elif c is None:
            compared = "-"
        elif c["only_here"] == c["missing"] == c["other_size"] == 0:
            compared = "same"
        else:
            compared = f"+{c['only_here']} ({c['only_here_mb']:.0f} MB), -{c['missing']}, {c['other_size']} other size"
        print(
            f"| {i} | {r['tool']} | {r['kind']} | {r['exit']} | {r['wall_s']:.1f} s | {program} | "
            f"{fmt(r['hashed_s'], ' s')} | {fmt(r['download_done_s'], ' s')} | {fmt(r['unpack_done_s'], ' s')} | "
            f"{r['cpu_s']:.1f} s ({r['user_s']:.1f} + {r['sys_s']:.1f}) | {r['other_cpu_s']:.1f} s | "
            f"{r['leantar_cpu_s']:.1f} s | {r['leantar_processes']}, {r['most_leantar_at_once']} | "
            f"{r['peak_tree_rss_mb']:.0f} MB | {fmt(r['disk_written_mb'], ' MB')} | "
            f"{r['build_files']}, {r['build_mb']:.0f} MB, {compared} | "
            f"{r['ltar_files']} .ltar, {r['ltar_mb']:.0f} MB | {r['load_before']:.2f}, {r['load_after']:.2f} |"
        )
    print()
    shown = set()
    for i, r in enumerate(report["runs"], 1):
        c = r["compared"]
        key = (r["tool"], r["cache_program"])
        if not c or r.get("reference") or key in shown or c["only_here"] == c["missing"] == c["other_size"] == 0:
            continue
        shown.add(key)
        print(f"Files of run {i} ({r['tool']}) against the first zan run:")
        print()
        for label, paths in (("only in run", c["examples_only_here"]), ("only in zan", c["examples_missing"]),
                             ("other size", c["examples_other_size"])):
            for p in paths:
                print(f"- {label}: `{p}`")
        print()
    for i, r in enumerate(report["runs"], 1):
        if r["cache_dir_other"]:
            print(f"Run {i} ({r['tool']}) also put these in the `.ltar` folder: "
                  + ", ".join(f"`{p}`" for p in r["cache_dir_other"]))
            print()
    failed = [r for r in report["runs"] if r["exit"] != 0 or (r["build"] and r["build"]["exit"] != 0)]
    for r in failed:
        log(f"{r['tool']} run from {r['kind']} failed with exit {r['exit']}:\n{r.get('stderr', '')}"
            + (f"\nstdout:\n{r['stdout']}" if r.get("stdout") else "")
            + (f"\nbuild of the cache program:\n{r['build'].get('output', '')}" if r["build"] else ""))
    sys.exit(1 if failed else 0)


if __name__ == "__main__":
    main()
