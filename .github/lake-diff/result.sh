#!/bin/bash
# result.sh LOG NAME...: one line for each package from the log of the
# lake_diff test: SAME, or DIFFERENT with the first differences. A package
# that the test skipped, or that neither the probe nor Lake can load, is
# NOT COMPARED. Exits with 1 unless each package is SAME.
log=$1
shift
touch "$log"
bad=0
for name in "$@"; do
  esc=$(printf '%s' "$name" | sed 's/[][\.*^$/]/\\&/g')
  head="^$esc\( (lakefile\.[a-z]*)\)\?: "
  if grep -q "${head}same |" "$log"; then
    line="$name: SAME"
  elif grep -q "${head}same, both fail" "$log"; then
    why=$(grep -A 2 "${head}same, both fail" "$log" | sed -n 's/^  lake  //p' | head -n 1)
    line="$name: NOT COMPARED, the probe and Lake both fail (lake: $why)"
  elif grep -q "${head}DIFFERENT" "$log"; then
    line="$name: DIFFERENT"
    n=$(grep -n "${head}DIFFERENT" "$log" | head -n 1 | cut -d: -f1)
    awk -v n="$n" 'NR == n { print; next } NR > n { if (/^ /) print; else exit }' "$log" \
      | head -n 20 | cut -c1-400
  else
    line="$name: NOT COMPARED, the test skipped it or stopped before it"
  fi
  echo "$line"
  if [ -n "${GITHUB_STEP_SUMMARY-}" ]; then
    echo "- $line" >> "$GITHUB_STEP_SUMMARY"
  fi
  case "$line" in
    "$name: SAME") echo "::notice::$line" ;;
    *) echo "::error::$line"; bad=1 ;;
  esac
done
exit $bad
