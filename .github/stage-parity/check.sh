#!/usr/bin/env bash
# Compare `zan cache stage` and `zan cache unstage` with the same commands
# of a real Lake.
#
# Usage: check.sh LAKE ZAN WORK LEAN
#
# The script builds a small project with the Lake artifact cache on, and
# writes the mappings with `lake build -o`. Then it runs each command with
# Lake and with zan in the same way. The exit codes must be equal, and the
# staging directories and the Lake caches must have the same file names
# and the same bytes. At the end it checks the cases where zan refuses a
# staging directory that Lake accepts.
set -euo pipefail

lake=$1
zan=$2
work=$3
lean=$4

rm -rf "$work"
mkdir -p "$work/demo/Demo" "$work/home"
work=$(cd "$work" && pwd)
demo="$work/demo"

export HOME="$work/home"
export LAKE_CONFIG="$work/lake-config.toml"
export ZAN_HOME="$work/zan/home" ZAN_CACHE_DIR="$work/zan/cache"
export ZAN_CONFIG_DIR="$work/zan/config" ELAN_HOME="$work/zan/elan"
export ZAN_OFFLINE=1 NO_COLOR=1
unset ZAN_TOOLCHAIN ELAN_TOOLCHAIN LAKE_CACHE_SERVICE \
  LAKE_CACHE_ARTIFACT_ENDPOINT LAKE_CACHE_REVISION_ENDPOINT

cat > "$LAKE_CONFIG" <<'EOF'
[[cache.service]]
name = "scoped"
kind = "s3"
artifactEndpoint = "https://cache.invalid/a"
revisionEndpoint = "https://cache.invalid/r"

[[cache.service]]
name = "flat"
kind = "s3"
artifactEndpoint = "https://cache.invalid/a"
revisionEndpoint = "https://cache.invalid/r"
hasPackageScopes = false
EOF

cd "$demo"
# zan reads this file to know which Lake writes the outputs files.
echo "leanprover/lean4:v$lean" > lean-toolchain
cat > lakefile.toml <<'EOF'
name = "demo"
defaultTargets = ["Demo"]

[[lean_lib]]
name = "Demo"
EOF
cat > Demo/Basic.lean <<'EOF'
def Demo.one : Nat := 1
EOF
cat > Demo.lean <<'EOF'
import Demo.Basic

def Demo.two : Nat := Demo.one + 1
EOF

LAKE_CACHE_DIR="$work/built" LAKE_ARTIFACT_CACHE=true "$lake" build -o mappings.jsonl
echo "mappings:"
cat mappings.jsonl
echo "artifacts in the Lake cache:"
ls "$work/built/artifacts"

failures=0
fail() {
  echo "FAIL: $*"
  failures=$((failures + 1))
}

# Run one command with Lake and with zan. `$1` is the name of the case,
# `$2` is the Lake cache of Lake, `$3` the Lake cache of zan. The rest is
# the command after `cache`.
both() {
  local name=$1 lake_cache=$2 zan_cache=$3
  shift 3
  local lake_status=0 zan_status=0
  echo "== $name: cache $*"
  LAKE_CACHE_DIR="$lake_cache" "$lake" cache "$@" > "$work/$name.lake.log" 2>&1 || lake_status=$?
  LAKE_CACHE_DIR="$zan_cache" "$zan" cache "$@" > "$work/$name.zan.log" 2>&1 || zan_status=$?
  if [ "$lake_status" != "$zan_status" ]; then
    fail "$name: Lake exits with $lake_status, zan with $zan_status"
    sed 's/^/  lake: /' "$work/$name.lake.log"
    sed 's/^/  zan: /' "$work/$name.zan.log"
  fi
}

# The trees must have the same file names and bytes. A tree that does not
# exist on both sides is equal.
same() {
  local name=$1 a=$2 b=$3
  if [ ! -e "$a" ] && [ ! -e "$b" ]; then
    return
  fi
  if ! diff -r "$a" "$b"; then
    fail "$name: $a and $b are not equal"
  fi
}

# stage. Lake and zan write to separate directories.
rm -rf "$work/stage-lake" "$work/stage-zan"
LAKE_CACHE_DIR="$work/built" "$lake" cache stage mappings.jsonl "$work/stage-lake"
LAKE_CACHE_DIR="$work/built" "$zan" cache stage mappings.jsonl "$work/stage-zan"
same stage "$work/stage-lake" "$work/stage-zan"
# Again, with files in the directories, and with `--force-overwrite`.
LAKE_CACHE_DIR="$work/built" "$lake" cache stage mappings.jsonl "$work/stage-lake"
LAKE_CACHE_DIR="$work/built" "$zan" cache stage mappings.jsonl "$work/stage-zan"
same stage-again "$work/stage-lake" "$work/stage-zan"
LAKE_CACHE_DIR="$work/built" "$lake" cache stage --force-overwrite mappings.jsonl "$work/stage-lake"
LAKE_CACHE_DIR="$work/built" "$zan" cache stage --force-overwrite mappings.jsonl "$work/stage-zan"
same stage-force "$work/stage-lake" "$work/stage-zan"
# A missing mappings file and a missing artifact.
both stage-no-file "$work/built" "$work/built" stage missing.jsonl "$work/stage-none"
mkdir -p "$work/empty-cache"
both stage-no-artifact "$work/empty-cache" "$work/empty-cache" stage mappings.jsonl "$work/stage-none"

# unstage. Each case starts with two empty Lake caches.
stage="$work/stage-lake"
unstage_case() {
  local name=$1
  shift
  rm -rf "$work/u-lake" "$work/u-zan"
  both "$name" "$work/u-lake" "$work/u-zan" unstage "$stage" "$@"
  same "$name" "$work/u-lake" "$work/u-zan"
}
unstage_case unstage
# Lake v4.36 writes no `scope` key here, and Lake v4.37 and later write
# `"scope": false`. Show the file, so that the log shows the version trap.
echo "an outputs file of Lake:"
cat "$(find "$work/u-lake/outputs" -name '*.json' | sort | head -n 1)"
echo
unstage_case unstage-root demo
unstage_case unstage-flat --service flat
unstage_case unstage-scope --service scoped --scope some/scope
unstage_case unstage-repo --service scoped --repo owner/name
unstage_case unstage-reservoir --service reservoir --repo owner/name
# Lake v4.37 and later refuse these two. Lake v4.36 accepts them.
unstage_case unstage-scoped-no-scope --service scoped
unstage_case unstage-flat-with-scope --service flat --scope some/scope
# Errors.
unstage_case unstage-scope-no-service --scope some/scope
unstage_case unstage-unknown-service --service nope
unstage_case unstage-unknown-package nope
unstage_case unstage-bad-repo --service scoped --repo not-a-repo

# unstage into a cache that has the files, without and with
# `--force-overwrite`.
rm -rf "$work/u-lake" "$work/u-zan"
both unstage-first "$work/u-lake" "$work/u-zan" unstage "$stage"
both unstage-kept "$work/u-lake" "$work/u-zan" unstage "$stage" --service flat
same unstage-kept "$work/u-lake" "$work/u-zan"
both unstage-force "$work/u-lake" "$work/u-zan" unstage "$stage" --service flat --force-overwrite
same unstage-force "$work/u-lake" "$work/u-zan"

# A staging directory from another job is not trusted. Lake copies these
# files, and zan refuses them: it exits with 1 and writes no outputs.
refused() {
  local name=$1 dir=$2
  local status=0
  rm -rf "$work/u-zan"
  LAKE_CACHE_DIR="$work/u-zan" "$zan" cache unstage "$dir" > "$work/$name.zan.log" 2>&1 || status=$?
  if [ "$status" != 1 ]; then
    fail "$name: zan exits with $status, not 1"
    cat "$work/$name.zan.log"
  elif [ -e "$work/u-zan/outputs" ]; then
    fail "$name: zan wrote outputs files"
  else
    echo "== $name: zan refuses, as it must"
    sed 's/^/  /' "$work/$name.zan.log"
  fi
}
first=$(ls "$stage" | grep -v '^outputs.jsonl$' | head -n 1)

rm -rf "$work/damaged"
cp -R "$stage" "$work/damaged"
chmod -R u+w "$work/damaged"
printf 'damaged' > "$work/damaged/$first"
refused damaged "$work/damaged"

rm -rf "$work/outside" "$work/elsewhere"
cp -R "$stage" "$work/outside"
chmod -R u+w "$work/outside"
mkdir -p "$work/elsewhere"
mv "$work/outside/$first" "$work/elsewhere/$first"
ln -s "$work/elsewhere/$first" "$work/outside/$first"
refused link-outside "$work/outside"

if [ "$failures" -ne 0 ]; then
  echo "$failures differences between Lake $lean and zan"
  exit 1
fi
echo "Lake $lean and zan agree"
