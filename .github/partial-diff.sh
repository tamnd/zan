#!/usr/bin/env bash
# Compare the plan from the lakefile probe with the plan from Lake's
# `translate-config` on one workspace. For each module, the two plans must
# give the same answer, or the plan from `translate-config` must say
# unknown. The script writes the JSON of `zan-dev partial-diff` to OUT and
# one row of counts to the step summary. It fails if a module is different.
#
# usage: partial-diff.sh WORKSPACE OUT
# TOOLCHAIN is the directory of the toolchain. ZAN_DEV is the path of
# zan-dev, or zan-dev on the PATH.
set -euo pipefail
workspace=$1 out=$2
mkdir -p "$(dirname "$out")"
status=0
"${ZAN_DEV:-zan-dev}" partial-diff "$workspace" --toolchain "$TOOLCHAIN" \
  --tools "$RUNNER_TEMP/probe-tools" --json > "$out" || status=$?
if ! jq -e . "$out" > /dev/null 2>&1; then
  echo "::error::zan-dev partial-diff failed with exit $status"
  exit 1
fi
jq -r '"\(.modules) modules: \(.equal) equal, \(.cannot_tell) cannot tell, \(.different) different, \(.with_files) with files, \(.equal_with_files) of them equal. Planned: \(.planned), \(.planned_cannot_tell) cannot tell, \(.planned_different) different.",
  (.cannot_tell_by_reason | to_entries[] | "cannot tell: \(.value): \(.key)"),
  (.differences + .planned_differences)[]' "$out" | tee -a "$GITHUB_STEP_SUMMARY"
if [ "$status" != 0 ]; then
  echo "::error::some modules have another answer when Lake's translate-config reads the lakefiles"
fi
exit "$status"
