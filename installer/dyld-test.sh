#!/bin/bash
# The programs and libraries of a toolchain on macOS, with a zan binary
# from this tree. CI runs it on macOS:
#
#   bash installer/dyld-test.sh target/debug/zan
#
# zan 0.0.4 and older made each file of a toolchain a hard link of its store
# object, and `lake` failed at times with "Library not loaded". The test has
# three parts:
#
# 1. zan installs a toolchain. No program or library has a second name, and
#    `lake build` works each time.
# 2. The steps of an install, 50 times, with the real `bin/lake` and its
#    libraries (crates/zan-store/tests/dyld.rs).
# 3. zan 0.0.4 installs the toolchain with hard links. `zan doctor` warns,
#    and one run of `lake --version` through the proxy repairs it.
#
# The test uses its own store and settings in a temporary directory.

set -euo pipefail

[ $# = 1 ] || {
    echo "usage: bash installer/dyld-test.sh <zan binary>" >&2
    exit 2
}
toolchain="leanprover/lean4:v4.37.1"
old_version="0.0.4"
builds=5
zan="$(cd "$(dirname "$1")" && pwd)/$(basename "$1")"
repo="$(cd "$(dirname "$0")/.." && pwd)"
work="$(mktemp -d)"
trap 'chmod -R u+w "$work"; rm -rf "$work"' EXIT
summary="${GITHUB_STEP_SUMMARY:-/dev/null}"

unset ZAN_TOOLCHAIN ELAN_TOOLCHAIN LAKE_CACHE_DIR
export ZAN_CONFIG_DIR="$work/config"
export ELAN_HOME="$work/elan"
bin="$work/bin"
mkdir -p "$bin"
cp "$zan" "$bin/zan"
for name in lake lean; do
    ln "$bin/zan" "$bin/$name"
done
export PATH="$bin:$PATH"

step() {
    printf '\n== %s\n' "$*" >&2
}

fail() {
    printf 'FAIL: %s\n' "$*" >&2
    exit 1
}

# The time in seconds, with milliseconds.
now() {
    perl -MTime::HiRes=time -e 'printf "%.3f", time'
}

# The seconds of `lake --version` through the proxy.
lake_version() {
    local start end
    start="$(now)"
    lake "+$toolchain" --version > /dev/null || fail "lake --version failed"
    end="$(now)"
    echo "$end - $start" | bc
}

# The directory of the toolchain in the store $ZAN_CACHE_DIR.
toolchain_dir() {
    dirname "$(dirname "$(find "$ZAN_CACHE_DIR/toolchains-v1" -maxdepth 3 -path '*/bin/lake' | head -1)")"
}

# The programs and libraries of the toolchain $1 with more than one name.
linked() {
    find "$1" -type f \( -perm +0111 -o -name '*.dylib' -o -name '*.so' \) -links +1
}

# Build a small project $build times, each time from the start.
build() {
    local project="$work/demo-$1"
    mkdir -p "$project"
    echo "$toolchain" > "$project/lean-toolchain"
    printf 'name = "demo"\ndefaultTargets = ["Demo"]\n\n[[lean_lib]]\nname = "Demo"\n' \
        > "$project/lakefile.toml"
    echo 'def hello : String := "world"' > "$project/Demo.lean"
    for i in $(seq 1 "$builds"); do
        rm -rf "$project/.lake"
        (cd "$project" && lake build) || fail "lake build $i of $builds failed ($1)"
    done
}

step "1. zan of this tree installs $toolchain"
export ZAN_CACHE_DIR="$work/cache-new"
zan toolchain install "$toolchain"
tc="$(toolchain_dir)"
checked="$(find "$tc" -type f \( -perm +0111 -o -name '*.dylib' -o -name '*.so' \) | wc -l)"
[ "$checked" -gt 20 ] || fail "only $checked programs and libraries in $tc"
links="$(linked "$tc")"
[ -z "$links" ] || fail "files with more than one name: $links"
echo "$checked programs and libraries, each with one name"
first="$(lake_version)"
echo "first lake --version of a new install: $first s" | tee -a "$summary"
build new

step "2. the steps of an install, with the real lake"
(cd "$repo" && ZAN_DYLD_TOOLCHAIN="$tc" cargo test -p zan-store --test dyld --locked -- --ignored)

step "3. zan $old_version installs $toolchain with hard links"
export ZAN_CACHE_DIR="$work/cache-old"
curl -LsSf --retry 5 -o "$work/install.sh" \
    "https://github.com/tamnd/zan/releases/download/v$old_version/install.sh"
ZAN_UNMANAGED_INSTALL="$work/old" sh "$work/install.sh"
"$work/old/zan" toolchain install "$toolchain"
tc="$(toolchain_dir)"
before="$(linked "$tc" | wc -l | tr -d ' ')"
[ "$before" -gt 20 ] || fail "zan $old_version left $before files with more than one name"
echo "$before programs and libraries are hard links"
zan doctor > "$work/doctor" 2>&1 || true
grep -q 'are hard links of store files' "$work/doctor" || {
    cat "$work/doctor" >&2
    fail "zan doctor does not report the hard links"
}
grep 'hard links of store files' "$work/doctor"

step "one run of lake --version repairs the toolchain"
seconds="$(lake_version)"
links="$(linked "$tc")"
[ -z "$links" ] || fail "files with more than one name after the repair: $links"
again="$(lake_version)"
echo "repair of $before files and lake --version: $seconds s, next lake --version: $again s" |
    tee -a "$summary"
zan doctor > "$work/doctor" 2>&1 || true
if grep -q 'of store files\|of a store file' "$work/doctor"; then
    cat "$work/doctor" >&2
    fail "zan doctor still reports hard links"
fi
build repaired
