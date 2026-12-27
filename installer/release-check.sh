#!/bin/sh
# Check a published release of zan as a new user gets it. Each way takes its
# command from the install page of the docs, runs it in a new HOME, and then
# makes and runs a first project in a new login shell:
#
#   sh installer/release-check.sh 0.0.4 curl curl-version
#   sh installer/release-check.sh --from 0.0.3 0.0.4 self-update
#   sh installer/release-check.sh 0.0.4 docker brew
#
# The ways:
#
#   curl          The `curl ... | sh` command of the docs.
#   curl-version  The same command with the version in the link.
#   self-update   Install <from> with the link of that version, then run
#                 `zan self update`. It needs --from.
#   docker        The `docker run` command of the docs, without -it, with a
#                 new volume in place of `zan`. It pulls the image first.
#   brew          The `brew install` command of the docs, in a new container
#                 of ghcr.io/homebrew/brew:latest.
#
# Each way ends with `zan --version`, which must say <version>, then
# `zan new demo`, `lake build` and `lake exe demo`, which must print
# "Hello, world!". A way that fails does not stop the others. The script exits
# with 1 if a way failed.
#
# The docs come from site/docs/installation.md of tamnd/zan-site, branch main.
# --docs <file> uses a local copy, and --site-ref <ref> another branch or
# commit. Each way downloads a version of Lean, about 3.5 GB on disk, and
# removes it at the end.

set -eu

usage() {
    echo "usage: sh installer/release-check.sh [--docs <file>] [--site-ref <ref>] [--from <version>] <version> <way>..." >&2
    exit 2
}

docs=""
site_ref="main"
from=""
while [ $# -gt 0 ]; do
    case "$1" in
        --docs | --site-ref | --from)
            [ $# -gt 1 ] || usage
            case "$1" in
                --docs) docs="$2" ;;
                --site-ref) site_ref="$2" ;;
                --from) from="${2#v}" ;;
            esac
            shift 2
            ;;
        -*) usage ;;
        *) break ;;
    esac
done
[ $# -ge 2 ] || usage
version="${1#v}"
shift
for way in "$@"; do
    case "$way" in
        curl | curl-version | docker | brew) ;;
        self-update)
            [ -n "$from" ] || {
                echo "release-check.sh: self-update needs --from <version>" >&2
                exit 2
            }
            ;;
        *)
            echo "release-check.sh: unknown way: $way" >&2
            usage
            ;;
    esac
done

work="$(mktemp -d 2> /dev/null || mktemp -d -t zan-release-check)"
cleanup() {
    chmod -R u+w "$work" 2> /dev/null || true
    rm -rf "$work"
}
trap cleanup EXIT
trap 'exit 130' INT TERM

step() {
    printf '\n== %s\n' "$*" >&2
}

fail() {
    printf 'FAIL: %s\n' "$*" >&2
    exit 1
}

if [ -z "$docs" ]; then
    docs="$work/installation.md"
    curl -LsSf --retry 5 -o "$docs" \
        "https://raw.githubusercontent.com/tamnd/zan-site/$site_ref/site/docs/installation.md"
fi
[ -f "$docs" ] || fail "there is no file $docs"

# The lines in the code blocks of the docs.
awk '/^```/ { inside = !inside; next } inside { print }' "$docs" > "$work/commands"

# command PATTERN: the one line of the code blocks that matches PATTERN.
command_of() {
    lines="$(grep -E "$1" "$work/commands" || true)"
    [ -n "$lines" ] || fail "the docs have no command that matches $1"
    [ "$(printf '%s\n' "$lines" | wc -l)" -eq 1 ] || fail "the docs have more than one command that matches $1"
    printf '%s\n' "$lines"
}

site="https://zan.tamnd.com"
install_sh="$site/install.sh"

# versioned COMMAND VERSION: COMMAND with VERSION in the link, as the docs say.
versioned() {
    grep -Eq "$site/[0-9][^/ ]*/install\\.sh" "$docs" || fail "the docs do not show a link with a version"
    printf '%s\n' "$1" | sed "s|$install_sh|$site/$2/install.sh|"
}

# The script that each way runs at the end, in a new login shell.
write_check() {
    cat > "$1" << EOF
set -eu
got="\$(zan --version)"
echo "\$got"
case "\$got" in
    "zan $version" | "zan $version "*) ;;
    *) echo "FAIL: zan --version says: \$got, not zan $version" >&2; exit 1 ;;
esac
cd "\$1"
zan new demo
cd demo
lake build
out="\$(lake exe demo)"
echo "\$out"
[ "\$out" = "Hello, world!" ] || { echo "FAIL: lake exe demo says: \$out" >&2; exit 1; }
EOF
}

# as_user HOME SCRIPT: run SCRIPT in a login shell of a new user with HOME,
# as a new terminal does. Only the PATH lines of the profiles add to PATH.
as_user() {
    env -i HOME="$1" PATH="/usr/local/bin:/usr/bin:/bin" USER="${USER:-user}" LOGNAME="${LOGNAME:-user}" \
        LANG=C.UTF-8 TERM=dumb bash -l -c "$2" < /dev/null
}

check_curl() {
    home="$work/$1/home"
    mkdir -p "$home"
    # A new user on Linux gets the files of /etc/skel, such as .bashrc.
    if [ -d /etc/skel ]; then
        cp -R /etc/skel/. "$home/"
    fi
    write_check "$work/$1/check.sh"
    step "$1: $2"
    as_user "$home" "$2"
    if [ -n "${3:-}" ]; then
        step "$1: in a new terminal: $3"
        as_user "$home" "zan --version && $3"
    fi
    step "$1: in a new terminal: zan --version, zan new demo, lake build, lake exe demo"
    as_user "$home" "sh '$work/$1/check.sh' \"\$HOME\""
}

check_docker() {
    cmd="$(command_of '^docker run ')"
    image="${cmd##* }"
    volume="zan-release-check-$$"
    # The container writes the project as root. Remove it with a container.
    trap 'docker run --rm -v "$work/docker:/work" "$image" rm -rf /work/demo > /dev/null 2>&1 || true
        docker volume rm -f "$volume" > /dev/null 2>&1 || true' EXIT
    case "$cmd" in
        *" -v zan:/zan "*) ;;
        *) fail "the docker command of the docs has no -v zan:/zan" ;;
    esac
    run="$(printf '%s\n' "$cmd" | sed "s| -it | |; s| -v zan:/zan | -v $volume:/zan |")"
    mkdir -p "$work/docker"
    write_check "$work/docker/check.sh"
    step "docker: docker pull $image"
    docker pull "$image"
    step "docker: $run bash /work/check.sh /work"
    (cd "$work/docker" && sh -c "$run bash /work/check.sh /work" < /dev/null)
}

check_brew() {
    cmd="$(command_of '^brew install ')"
    image="ghcr.io/homebrew/brew:latest"
    mkdir -p "$work/brew"
    write_check "$work/brew/check.sh"
    chmod -R a+rX "$work/brew"
    step "brew: docker pull $image"
    docker pull "$image"
    step "brew: $cmd, in a new container of $image"
    docker run --rm -v "$work/brew:/check:ro" "$image" bash -l -c "$cmd && sh /check/check.sh \"\$HOME\"" < /dev/null
}

results=""
status=0
for way in "$@"; do
    start="$(date +%s)"
    rc=0
    case "$way" in
        curl) (check_curl curl "$(command_of "^curl .*$install_sh \\| sh\$")") || rc=$? ;;
        curl-version) (check_curl curl-version "$(versioned "$(command_of "^curl .*$install_sh \\| sh\$")" "$version")") || rc=$? ;;
        self-update) (check_curl self-update "$(versioned "$(command_of "^curl .*$install_sh \\| sh\$")" "$from")" "zan self update") || rc=$? ;;
        docker) (check_docker) || rc=$? ;;
        brew) (check_brew) || rc=$? ;;
    esac
    secs=$(($(date +%s) - start))
    if [ "$rc" = 0 ]; then
        results="$results$(printf '%-13s ok    %ss' "$way" "$secs")
"
    else
        results="$results$(printf '%-13s FAIL  %ss (exit %s)' "$way" "$secs" "$rc")
"
        status=1
    fi
    if [ -d "$work/$way/home" ]; then
        chmod -R u+w "$work/$way/home" 2> /dev/null || true
        rm -rf "${work:?}/$way/home"
    fi
done

printf '\nzan %s:\n%s' "$version" "$results" >&2
exit "$status"
