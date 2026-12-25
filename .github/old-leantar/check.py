"""Check the `cache.got` event of a `zan --json cache get` run.

Usage: check.py unpack FILE | check.py fresh FILE | check.py any FILE

unpack: the run unpacked at least one file with the fork of tamnd/leantar
        and had no failure of `leantar`.
fresh:  the run unpacked no file and found the files up to date.
any:    the run had no failure of `leantar` and no missing file.
"""

import json
import sys


def main() -> int:
    mode, path = sys.argv[1], sys.argv[2]
    got = []
    with open(path, encoding="utf-8") as lines:
        for line in lines:
            line = line.strip()
            if not line.startswith("{"):
                continue
            event = json.loads(line)
            if event.get("type") in ("cache.detail", "warning", "error"):
                print(f"{path}: {json.dumps(event, sort_keys=True)}")
            if event.get("type") == "cache.got":
                got.append(event)
    if len(got) != 1:
        print(f"{path}: {len(got)} cache.got events, not 1", file=sys.stderr)
        return 1
    event = got[0]
    print(f"{path}: {json.dumps(event, sort_keys=True)}")
    bad = []
    if event.get("leantar_failures") != 0:
        bad.append(f"leantar_failures is {event.get('leantar_failures')!r}, not 0")
    if event.get("missing"):
        bad.append(f"{event.get('missing')} files are missing")
    if mode == "unpack":
        if event.get("leantar") != "fork":
            bad.append(f"leantar is {event.get('leantar')!r}, not 'fork'")
        if not event.get("unpacked"):
            bad.append("nothing was unpacked")
    elif mode == "fresh":
        if event.get("unpacked"):
            bad.append(f"{event.get('unpacked')} files were unpacked, not 0")
        if not event.get("up_to_date"):
            bad.append("no file is up to date")
    elif mode != "any":
        bad.append(f"unknown mode {mode!r}")
    for why in bad:
        print(f"{path}: {why}", file=sys.stderr)
    return 1 if bad else 0


if __name__ == "__main__":
    sys.exit(main())
