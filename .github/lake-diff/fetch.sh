#!/bin/sh
# fetch.sh CORPUS NAME URL REV: put the lakefile, lean-toolchain and
# lake-manifest.json of NAME at REV (a commit or a tag) in CORPUS/NAME, and
# print the commit. With no URL, NAME is a lakefile of our own in this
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
git init -q "$dir"
git -C "$dir" remote add origin "$url"
git -C "$dir" config core.sparseCheckout true
printf '/lakefile.*\n/lean-toolchain\n/lake-manifest.json\n' > "$dir/.git/info/sparse-checkout"
if ! git -C "$dir" fetch -q --depth 1 --filter=blob:none origin "$rev"; then
  echo "$name: $url has no $rev"
  rm -rf "$dir"
  exit 0
fi
git -C "$dir" checkout -q FETCH_HEAD
echo "$name: $url $rev commit $(git -C "$dir" rev-parse HEAD)"
