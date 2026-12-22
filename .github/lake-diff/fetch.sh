#!/bin/sh
# fetch.sh CORPUS NAME URL REV: put the lakefile, lean-toolchain and
# lake-manifest.json of NAME at REV (a commit or a ref such as
# refs/tags/v4.37.0) in CORPUS/NAME, and print the commit. A ref that the
# remote does not have skips the package. Any other failure stops the
# script after 3 tries. With no URL, NAME is a lakefile of our own in this
# directory.
set -eu
corpus=$1 name=$2 url=${3-} rev=${4-}
dir="$corpus/$name"
mkdir -p "$dir"
if [ -z "$url" ]; then
  cp "$(dirname "$0")/$name"/* "$dir/"
  echo "$name: our own lakefile, sha256 $(sha256sum "$dir"/lakefile.* | cut -c1-64)"
  exit 0
fi

# try COMMAND...: run COMMAND up to 3 times, 10 s apart.
try() {
  n=1
  until "$@"; do
    if [ "$n" -ge 3 ]; then
      echo "$name: failed 3 times: $*" >&2
      return 1
    fi
    n=$((n + 1))
    sleep 10
  done
}

case $rev in
  refs/*)
    # Exit code 2 means that the remote has no such ref.
    n=1
    while :; do
      code=0
      git ls-remote --exit-code "$url" "$rev" > /dev/null || code=$?
      [ "$code" -eq 0 ] && break
      if [ "$code" -eq 2 ]; then
        echo "$name: $url has no $rev, so it is skipped"
        if [ -n "${GITHUB_STEP_SUMMARY-}" ]; then
          echo "- $name: skipped, $url has no $rev" >> "$GITHUB_STEP_SUMMARY"
        fi
        rm -rf "$dir"
        exit 0
      fi
      if [ "$n" -ge 3 ]; then
        echo "$name: git ls-remote $url failed 3 times (exit code $code)" >&2
        exit 1
      fi
      n=$((n + 1))
      sleep 10
    done
    ;;
esac

git init -q "$dir"
git -C "$dir" remote add origin "$url"
git -C "$dir" config core.sparseCheckout true
printf '/lakefile.*\n/lean-toolchain\n/lake-manifest.json\n' > "$dir/.git/info/sparse-checkout"
try git -C "$dir" fetch -q --depth 1 --filter=blob:none origin "$rev"
try git -C "$dir" checkout -q FETCH_HEAD
echo "$name: $url $rev commit $(git -C "$dir" rev-parse HEAD)"
