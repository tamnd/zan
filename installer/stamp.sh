#!/bin/sh
# Write the version and the checksums of a release into an installer.
#
#   installer/stamp.sh <installer> <version> <sha256.sum> > <output>
#
# The installer has two lines that end with `# zan-stamp: version` and
# `# zan-stamp: checksums`. This script puts the version and the text of the
# checksum file in place of the empty string `""` on those lines. A stamped
# installer installs that release and checks the archive against the
# checksums in the installer, so it does not need the GitHub API.

set -eu

if [ $# -ne 3 ]; then
    echo "usage: stamp.sh <installer> <version> <sha256.sum>" >&2
    exit 2
fi

installer="$1"
version="${2#v}"
sums="$3"

case "$version" in
    *[!0-9A-Za-z.+-]* | "")
        echo "stamp.sh: \`$version\` is not a version" >&2
        exit 1
        ;;
esac
# The checksums go in single quotes, so they must not have a quote.
if tr -d '\r' < "$sums" | grep -qv '^[0-9a-f]\{64\}  *\*\{0,1\}[A-Za-z0-9._-]*$'; then
    echo "stamp.sh: $sums has a line that is not \`<sha256>  <file>\`" >&2
    exit 1
fi
for mark in version checksums; do
    if [ "$(grep -c "\"\" # zan-stamp: $mark\$" "$installer")" != 1 ]; then
        echo "stamp.sh: $installer does not have one \`# zan-stamp: $mark\` line" >&2
        exit 1
    fi
done

# awk does not take a newline in `-v`, so the checksums go through the
# environment.
ZAN_STAMP_VERSION="$version" ZAN_STAMP_CHECKSUMS="$(tr -d '\r' < "$sums")" awk '
    /"" # zan-stamp: version$/ { sub(/""/, "\"" ENVIRON["ZAN_STAMP_VERSION"] "\"") }
    /"" # zan-stamp: checksums$/ { sub(/""/, "'\''" ENVIRON["ZAN_STAMP_CHECKSUMS"] "'\''") }
    { print }
' "$installer"
