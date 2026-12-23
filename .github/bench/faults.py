"""A cache server on this computer that fails some requests on purpose.

usage: faults.py DIR PORT FAIL DELAY [TOOLS]

It serves the files of DIR at /mathlib4-master/f/<name>, the layout of the
Mathlib cache, over HTTP/1.1 on 127.0.0.1:PORT. It takes Range requests.
With TOOLS, it also serves the archives of a tamnd/leantar release in TOOLS
at /leantar/<tag>/<name>, for ZAN_LEANTAR_URL=http://127.0.0.1:PORT/leantar.
These requests fail in the same way, and "tools" counts them.

FAIL is the part of the requests that fail, for example 0.01. A failure is
one of these, in turn: a 500, a 503, a connection that closes before the
response, and a body that stops at half its length.

DELAY is the part of the requests that wait 0.5 to 3 seconds before the
response, for example 0.05.

GET /stats gives the counts as JSON.
"""

import itertools
import json
import os
import random
import re
import sys
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

root, port, fail, delay = sys.argv[1], int(sys.argv[2]), float(sys.argv[3]), float(sys.argv[4])
tools = sys.argv[5] if len(sys.argv) > 5 else None
NAME = re.compile(r"^/mathlib4-master/f/([0-9A-Za-z]+\.ltar)$")
TOOL = re.compile(r"^/leantar/[0-9A-Za-z._-]+/(leantar-[0-9A-Za-z._-]+\.(?:tar\.gz|zip))$")
KINDS = ["500", "503", "close", "short"]
kind_cycle = itertools.cycle(KINDS)
lock = threading.Lock()
stats = {"requests": 0, "tools": 0, "ranges": 0, "delayed": 0, "missing": 0, "bytes": 0}
stats.update({k: 0 for k in KINDS})


def count(key, n=1):
    with lock:
        stats[key] += n


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *args):
        pass

    def do_GET(self):
        if self.path == "/stats":
            with lock:
                body = json.dumps(stats).encode()
            self.send_response(200)
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)
            return
        count("requests")
        m = NAME.match(self.path.split("?")[0])
        path = m and os.path.join(root, m.group(1))
        t = tools and TOOL.match(self.path.split("?")[0])
        if t:
            count("tools")
            path = os.path.join(tools, t.group(1))
        if not path or not os.path.isfile(path):
            count("missing")
            self.send_response(404)
            self.send_header("Content-Length", "0")
            self.end_headers()
            return
        if random.random() < delay:
            count("delayed")
            time.sleep(random.uniform(0.5, 3.0))
        kind = None
        if random.random() < fail:
            with lock:
                kind = next(kind_cycle)
            count(kind)
        if kind in ("500", "503"):
            self.send_response(int(kind))
            self.send_header("Content-Length", "0")
            self.end_headers()
            return
        if kind == "close":
            self.close_connection = True
            return
        size = os.path.getsize(path)
        start, end = 0, size - 1
        header = self.headers.get("Range")
        r = header and re.match(r"^bytes=(\d+)-(\d*)$", header.strip())
        if r:
            count("ranges")
            start = int(r.group(1))
            if r.group(2):
                end = min(int(r.group(2)), size - 1)
            if start > end:
                self.send_response(416)
                self.send_header("Content-Range", f"bytes */{size}")
                self.send_header("Content-Length", "0")
                self.end_headers()
                return
            self.send_response(206)
            self.send_header("Content-Range", f"bytes {start}-{end}/{size}")
        else:
            self.send_response(200)
        length = end - start + 1
        self.send_header("Content-Type", "application/octet-stream")
        self.send_header("Content-Length", str(length))
        self.send_header("Accept-Ranges", "bytes")
        self.end_headers()
        send = length // 2 if kind == "short" else length
        with open(path, "rb") as f:
            f.seek(start)
            left = send
            while left > 0:
                block = f.read(min(left, 1 << 20))
                if not block:
                    break
                self.wfile.write(block)
                left -= len(block)
        count("bytes", send)
        if kind == "short":
            self.wfile.flush()
            self.close_connection = True


ThreadingHTTPServer.request_queue_size = 256
server = ThreadingHTTPServer(("127.0.0.1", port), Handler)
server.daemon_threads = True
server.serve_forever()
