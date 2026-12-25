"""Temporary (clone-tree2 bench): change build files of a project until a
stop file is there, as a person or a tool that works in the project.

Arguments: root stop-file. Each step picks a build file and appends a
byte, changes the first byte or cuts the file to half its size. At the
end, print the number of changes.
"""
import os
import random
import sys
import time

root, stop = sys.argv[1], sys.argv[2]
ends = (".olean", ".ilean", ".trace", ".hash", ".c", ".ir")
files = [
    os.path.join(d, f)
    for d, _, names in os.walk(root)
    for f in names
    if f.endswith(ends)
]
random.seed(1)
n = 0
while files and not os.path.exists(stop):
    path = random.choice(files)
    try:
        if n % 3 == 0:
            with open(path, "ab") as f:
                f.write(b"x")
        elif n % 3 == 1:
            with open(path, "r+b") as f:
                first = f.read(1)
                f.seek(0)
                f.write(bytes([first[0] ^ 1]) if first else b"x")
        else:
            os.truncate(path, os.path.getsize(path) // 2)
    except OSError:
        pass
    n += 1
    time.sleep(0.001)
print(n)
