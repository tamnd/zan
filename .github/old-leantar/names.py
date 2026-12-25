"""Compare the names of the .ltar files of zan with those of Mathlib.

Usage:
  names.py copy ZAN LAKE  copy each .ltar file of ZAN into the new
                          directory LAKE
  names.py cmp ZAN LAKE   fail if ZAN and LAKE do not have the same .ltar
                          names, or have under 1000

ZAN has the files of `zan cache get`. After `copy`, Mathlib's own
`lake exe cache get-` with MATHLIB_CACHE_DIR=LAKE downloads the files that
it needs and zan does not have, and `lake exe cache clean` removes the
files that it does not need. So LAKE then has the names of Mathlib.
"""

import os
import shutil
import sys


def names(path):
    return {name for name in os.listdir(path) if name.endswith(".ltar")}


def main() -> int:
    mode, zan, lake = sys.argv[1], sys.argv[2], sys.argv[3]
    if mode == "copy":
        os.makedirs(lake)
        for name in sorted(names(zan)):
            shutil.copyfile(os.path.join(zan, name), os.path.join(lake, name))
        return 0
    if mode != "cmp":
        print(f"unknown mode {mode!r}", file=sys.stderr)
        return 2
    a, b = names(zan), names(lake)
    only_zan, only_lake = sorted(a - b), sorted(b - a)
    print(f"zan: {len(a)} names, Mathlib: {len(b)} names")
    print(f"only zan: {len(only_zan)}, only Mathlib: {len(only_lake)}")
    for name in only_zan[:10]:
        print(f"  only zan: {name}")
    for name in only_lake[:10]:
        print(f"  only Mathlib: {name}")
    if only_zan or only_lake:
        print("DIFFERENT NAMES", file=sys.stderr)
        return 1
    if len(a) < 1000:
        print(f"only {len(a)} names, not at least 1000", file=sys.stderr)
        return 1
    print("SAME NAMES")
    return 0


if __name__ == "__main__":
    sys.exit(main())
