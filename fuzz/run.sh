#!/usr/bin/env bash
# Run each fuzz test for some seconds, four tests at a time.
#
# usage: run.sh SECONDS
#
# An input that takes more than 10 seconds or 2 GB of memory is a fault too.
set -euo pipefail
cd "$(dirname "$0")"

# A cargo-fuzz from a release builds for musl, which can't have the checks of
# memory. So name the target of this computer.
HOST=$(rustc --print host-tuple)
export HOST

one() {
  local log
  log=$(mktemp)
  if cargo fuzz run --target "$HOST" "$2" -- "-max_total_time=$1" -timeout=10 -rss_limit_mb=2048 > "$log" 2>&1; then
    echo "ok    $2: $(grep -E '^Done [0-9]+ runs' "$log")"
  else
    echo "FAULT $2"
    # What went wrong, and then the input. The lines between are addresses.
    grep -A 4 'panicked at' "$log" | cut -c 1-2000 || true
    grep -v -E '^ *#[0-9]+' "$log" | tail -n 40
    exit 1
  fi
}
export -f one

cargo fuzz build --target "$HOST"
cargo fuzz list | xargs -P 4 -I '{}' bash -c 'one "$@"' one "$1" '{}'
