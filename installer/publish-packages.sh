#!/bin/sh
# Open the pull requests that update zan in the Homebrew tap and the Scoop
# bucket to a release.
#
#   installer/publish-packages.sh [--dry-run] <version>
#
# The script downloads sha256.sum of the release and the five archives that
# the packages use, and checks each archive against its checksum. Then it
# writes the formula and the manifest with packages.sh. For tamnd/homebrew-tap
# (Formula/zan.rb) and tamnd/scoop-bucket (bucket/zan.json), it clones the
# default branch, puts the new file in place and shows the diff. Without
# --dry-run, it commits on the branch zan-<version>, pushes it and opens a pull
# request with `gh pr create --head zan-<version> --base <default branch>`.
# A file that does not change gives no pull request.
#
# --dry-run downloads and checks the same files and shows both diffs, but it
# makes no branch, no commit, no push and no pull request.
#
# The script needs curl, git and gh. It reads no token. git and gh use the
# credentials that are set up for them, and the clones get the plain URL of
# the repository from `gh repo clone`.

set -eu

usage() {
    echo "usage: publish-packages.sh [--dry-run] <version>" >&2
    exit 2
}

dry_run=false
case "${1-}" in
    --dry-run)
        dry_run=true
        shift
        ;;
    -*) usage ;;
esac
[ $# -eq 1 ] || usage
version="${1#v}"

# Only X.Y.Z with an optional pre-release part.
if ! printf '%s\n' "$version" | grep -Eq '^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)(-[0-9A-Za-z.-]+)?$'; then
    echo "publish-packages.sh: $version is not a release version such as 0.0.4" >&2
    exit 2
fi

for tool in curl git gh; do
    command -v "$tool" > /dev/null || {
        echo "publish-packages.sh: $tool is not on PATH" >&2
        exit 1
    }
done

here="$(cd "$(dirname "$0")" && pwd)"
base="https://github.com/tamnd/zan/releases/download/v$version"
branch="zan-$version"
work="$(mktemp -d 2> /dev/null || mktemp -d -t zan-publish)"
trap 'rm -rf "$work"' EXIT

say() {
    printf '%s\n' "$*" >&2
}

# Print the SHA-256 of a file.
sha256() {
    if command -v sha256sum > /dev/null; then
        sha256sum "$1" | cut -d ' ' -f 1
    else
        shasum -a 256 "$1" | cut -d ' ' -f 1
    fi
}

say "Downloading sha256.sum of zan $version"
curl -fsSL --retry 3 -o "$work/sha256.sum" "$base/sha256.sum" || {
    say "publish-packages.sh: cannot download $base/sha256.sum. Is zan $version released?"
    exit 1
}

# Check the five archives of the packages against sha256.sum.
for archive in zan-aarch64-apple-darwin.tar.gz zan-x86_64-apple-darwin.tar.gz \
    zan-aarch64-unknown-linux-musl.tar.gz zan-x86_64-unknown-linux-musl.tar.gz \
    zan-x86_64-pc-windows-msvc.zip; do
    want="$(tr -d '\r' < "$work/sha256.sum" | awk -v f="$archive" '{ sub(/^\*/, "", $2) } $2 == f { print $1 }')"
    # One line of 64 hex digits: no checksum or two give something else.
    case "$want" in
        *[!0-9a-f]* | "") want="" ;;
    esac
    if [ "${#want}" -ne 64 ]; then
        say "publish-packages.sh: sha256.sum has no single checksum for $archive"
        exit 1
    fi
    curl -fsSL --retry 3 -o "$work/$archive" "$base/$archive" || {
        say "publish-packages.sh: cannot download $base/$archive"
        exit 1
    }
    got="$(sha256 "$work/$archive")"
    if [ "$got" != "$want" ]; then
        say "publish-packages.sh: $archive has the SHA-256 $got, but sha256.sum says $want"
        exit 1
    fi
    rm -f "$work/$archive"
    say "Checked $archive"
done

sh "$here/packages.sh" "$version" "$work/sha256.sum" "$work/pkg"

# Put one package file in its repository and open the pull request.
publish() {
    repo="$1"
    file="$2"
    new="$3"
    title="$4"
    dir="$work/$(basename "$repo")"

    say ""
    say "== $repo: $file"
    gh repo clone "$repo" "$dir" -- --depth 1 --quiet
    default="$(git -C "$dir" symbolic-ref --short HEAD)"
    mkdir -p "$(dirname "$dir/$file")"
    cp "$new" "$dir/$file"
    git -C "$dir" add -- "$file"
    if git -C "$dir" diff --cached --quiet; then
        say "$file is the same as on $default. No pull request."
        return
    fi
    git -C "$dir" --no-pager diff --cached --stat >&2
    git -C "$dir" --no-pager diff --cached >&2
    if $dry_run; then
        say "Dry run: no branch, no commit, no push and no pull request for $repo."
        return
    fi
    if git -C "$dir" ls-remote --exit-code --heads origin "$branch" > /dev/null; then
        say "publish-packages.sh: $repo has a branch $branch already. Delete it or merge its pull request first."
        exit 1
    fi
    git -C "$dir" switch --quiet -c "$branch"
    git -C "$dir" commit --quiet -m "$title"
    git -C "$dir" push --quiet -u origin "$branch"
    gh pr create -R "$repo" --head "$branch" --base "$default" --title "$title" \
        --body "zan $version: https://github.com/tamnd/zan/releases/tag/v$version"
}

publish tamnd/homebrew-tap Formula/zan.rb "$work/pkg/zan.rb" "Update zan to $version"
publish tamnd/scoop-bucket bucket/zan.json "$work/pkg/zan.json" "Update zan to $version"
