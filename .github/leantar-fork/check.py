"""Check that a `zan --json` run unpacked the Mathlib cache with the fork.

Usage: check.py FILE

FILE has the JSON lines of the run. Its `cache.got` event must say
`"leantar": "fork"` and `"leantar_failures": 0`, and the run must have
unpacked at least one file. So the fallback of zan to the `leantar` of the
toolchain cannot hide a fault of the fork in CI.
"""

import json
import sys


def main() -> int:
    path = sys.argv[1]
    got = []
    with open(path, encoding="utf-8") as lines:
        for line in lines:
            line = line.strip()
            if not line.startswith("{"):
                continue
            event = json.loads(line)
            if event.get("type") == "cache.detail":
                print(f"{path}: detail: {event.get('message')}")
            if event.get("type") == "cache.got":
                got.append(event)
    if len(got) != 1:
        print(f"{path}: {len(got)} cache.got events, not 1", file=sys.stderr)
        return 1
    event = got[0]
    print(f"{path}: {json.dumps(event, sort_keys=True)}")
    bad = []
    if event.get("leantar") != "fork":
        bad.append(f"leantar is {event.get('leantar')!r}, not 'fork'")
    if event.get("leantar_failures") != 0:
        bad.append(f"leantar_failures is {event.get('leantar_failures')!r}, not 0")
    if not event.get("unpacked"):
        bad.append("nothing was unpacked")
    for why in bad:
        print(f"{path}: {why}", file=sys.stderr)
    return 1 if bad else 0


if __name__ == "__main__":
    sys.exit(main())
