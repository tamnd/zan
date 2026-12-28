#!/bin/sh
# Test `zan self update` from one release to a newer one. The release
# workflow runs it on Linux and macOS after it publishes a release:
#
#   sh installer/update-test.sh 0.0.3 0.0.4
#   sh installer/update-test.sh --pin 0.0.4-rc.1 0.0.4
#
# It installs <from> with the install.sh of that release, and then the zan
# of <from> updates itself. Without --pin, zan looks for the newest release,
# and that must be <to>. With --pin, zan gets `--version <to>`.
#
# With --local <binary>, the test checks an update before the release of
# <to>. <binary> must be a build that says `zan <to>`. The test serves it
# from a local HTTPS server as the only release, with the archive and the
# checksum file that a release has, and points the zan of <from> at that
# server. It needs python3 and openssl, and minisign if <from> is after
# 0.5.0. <from> must be a published release:
#
#   sh installer/update-test.sh --local target/release/zan 0.0.3 0.0.4
#
# The test uses a new HOME in a temporary directory, so it does not change
# the profiles of the user that runs it.

set -eu

pin=0
local_bin=""
while [ $# -gt 0 ]; do
    case "$1" in
        --pin) pin=1 ;;
        --local)
            [ $# -gt 1 ] || break
            local_bin="$2"
            shift
            ;;
        *) break ;;
    esac
    shift
done
[ $# = 2 ] || {
    echo "usage: sh installer/update-test.sh [--pin] [--local <binary>] <from> <to>" >&2
    exit 2
}
from="$1"
to="$2"
base="https://github.com/tamnd/zan/releases/download"
if [ -n "$local_bin" ]; then
    [ -x "$local_bin" ] || {
        echo "update-test.sh: $local_bin is not a program" >&2
        exit 2
    }
    local_bin="$(cd "$(dirname "$local_bin")" && pwd)/$(basename "$local_bin")"
fi

work="$(mktemp -d 2> /dev/null || mktemp -d -t zan-update-test)"
server=""
cleanup() {
    if [ -n "$server" ]; then
        kill "$server" 2> /dev/null || true
    fi
    rm -rf "$work"
}
trap cleanup EXIT
trap 'exit 130' INT TERM
unset ZAN_HOME ZAN_INSTALL_DIR ZAN_NO_MODIFY_PATH ZAN_UNMANAGED_INSTALL ZAN_VERSION \
    ZAN_INSTALLER_DOWNLOAD_URL ZAN_RELEASES_URL ZAN_RELEASE_KEY SSL_CERT_FILE \
    XDG_DATA_HOME XDG_CONFIG_HOME XDG_BIN_HOME ZDOTDIR ELAN_HOME
HOME="$work/home"
export HOME
mkdir -p "$HOME"
bin="$HOME/.local/bin"
receipt="$HOME/.local/share/zan/receipt.json"
proxies="zanx lean lake leanc leanmake leanchecker lean-beam lean-beam-mcp"

step() {
    printf '\n== %s\n' "$*" >&2
}

fail() {
    printf 'FAIL: %s\n' "$*" >&2
    if [ -f "$receipt" ]; then
        cat "$receipt" >&2
    fi
    exit 1
}

inode() {
    # shellcheck disable=SC2012
    ls -id "$1" | awk '{print $1}'
}

check_version() {
    got="$("$bin/zan" --version)"
    case "$got" in
        "zan $1" | "zan $1 "*) ;;
        *) fail "zan --version says: $got, not zan $1" ;;
    esac
    for name in $proxies; do
        [ "$(inode "$bin/$name")" = "$(inode "$bin/zan")" ] || fail "$name is not a hard link to zan"
    done
    grep -Fq "\"version\": \"$1\"" "$receipt" || fail "the receipt does not say version $1"
}

# Run zan, show its output, and keep the output in $work/out.
run() {
    status=0
    "$bin/zan" "$@" > "$work/out" 2>&1 || status=$?
    cat "$work/out" >&2
    [ "$status" = 0 ] || fail "zan $* exits with $status"
}

expect() {
    grep -Fq "$1" "$work/out" || fail "zan does not say: $1"
}

# Serve <binary> as the release <to> from a local HTTPS server, and point
# zan at it. zan uses only HTTPS, so the test makes a CA for the server and
# gives it to zan with SSL_CERT_FILE.
serve() {
    target="$(sed -n 's/.*"target": *"\([^"]*\)".*/\1/p' "$receipt")"
    [ -n "$target" ] || fail "the receipt has no target"
    case "$target" in
        *windows*) fail "--local does not make zip archives" ;;
    esac
    mirror="$work/mirror"
    mkdir -p "$mirror/v$to" "$work/pack/zan-$target"
    cp "$local_bin" "$work/pack/zan-$target/zan"
    archive="zan-$target.tar.gz"
    (cd "$work/pack" && tar -czf "$mirror/v$to/$archive" "zan-$target")
    (cd "$mirror/v$to" && python3 -c '
import hashlib, sys
name = sys.argv[1]
with open(name, "rb") as f:
    print(hashlib.sha256(f.read()).hexdigest() + "  " + name)
' "$archive" > sha256.sum)
    # A zan after 0.5.0 also wants a signature. Sign with a new key, and
    # give its public key to zan.
    if command -v minisign > /dev/null; then
        minisign -G -W -p "$work/sign.pub" -s "$work/sign.key" > /dev/null
        minisign -S -W -s "$work/sign.key" -t "zan $to" \
            -x "$mirror/v$to/sha256.sum.minisig" -m "$mirror/v$to/sha256.sum"
        ZAN_RELEASE_KEY="$(cat "$work/sign.pub")"
        export ZAN_RELEASE_KEY
    fi
    printf '[{"tag_name": "v%s", "draft": false, "prerelease": false, "assets": [{"name": "%s"}]}]\n' \
        "$to" "$archive" > "$mirror/releases.json"

    tls="$work/tls"
    mkdir -p "$tls"
    printf 'basicConstraints=CA:FALSE\nsubjectAltName=IP:127.0.0.1\n' > "$tls/ext"
    openssl req -x509 -newkey rsa:2048 -nodes -days 1 -subj "/CN=zan update test CA" \
        -keyout "$tls/ca.key" -out "$tls/ca.pem" 2> /dev/null
    openssl req -newkey rsa:2048 -nodes -subj "/CN=127.0.0.1" \
        -keyout "$tls/key.pem" -out "$tls/req.pem" 2> /dev/null
    openssl x509 -req -in "$tls/req.pem" -CA "$tls/ca.pem" -CAkey "$tls/ca.key" \
        -CAcreateserial -days 1 -extfile "$tls/ext" -out "$tls/cert.pem" 2> /dev/null

    python3 -c '
import functools, http.server, ssl, sys
root, cert, key, port_file = sys.argv[1:5]
handler = functools.partial(http.server.SimpleHTTPRequestHandler, directory=root)
httpd = http.server.ThreadingHTTPServer(("127.0.0.1", 0), handler)
context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
context.load_cert_chain(cert, key)
httpd.socket = context.wrap_socket(httpd.socket, server_side=True)
with open(port_file + ".tmp", "w") as f:
    f.write(str(httpd.server_address[1]))
import os
os.rename(port_file + ".tmp", port_file)
httpd.serve_forever()
' "$mirror" "$tls/cert.pem" "$tls/key.pem" "$work/port" 2> "$work/server.log" &
    server=$!
    tries=0
    while [ ! -s "$work/port" ]; do
        tries=$((tries + 1))
        [ "$tries" -lt 100 ] || fail "the local server did not start: $(cat "$work/server.log")"
        sleep 0.1
    done
    url="https://127.0.0.1:$(cat "$work/port")"
    ZAN_RELEASES_URL="$url/releases.json"
    ZAN_INSTALLER_DOWNLOAD_URL="$url"
    SSL_CERT_FILE="$tls/ca.pem"
    export ZAN_RELEASES_URL ZAN_INSTALLER_DOWNLOAD_URL SSL_CERT_FILE
    printf 'zan %s is served from %s as the release %s.\n' "$local_bin" "$url" "$to" >&2
}

step "Install zan $from with the install.sh of zan $from"
curl -LsSf --retry 5 -o "$work/install.sh" "$base/v$from/install.sh"
sh "$work/install.sh" --version "$from"
check_version "$from"

# install.sh of zan 0.0.10 and older makes no `elan`. Add it as a newer
# install.sh does, so that the update must link it again.
if [ ! -e "$bin/elan" ]; then
    ln "$bin/zan" "$bin/elan"
    sed -e 's/"proxies": \[/&"elan", /' "$receipt" > "$work/receipt"
    cp "$work/receipt" "$receipt"
fi
proxies="$proxies elan"
check_version "$from"

if [ -n "$local_bin" ]; then
    step "Serve $local_bin as zan $to"
    serve
fi

if [ "$pin" = 1 ]; then
    set -- --version "$to"
else
    set --
fi

step "zan self update --dry-run $*"
run self update --dry-run "$@"
expect "Would update zan from $from to $to"
check_version "$from"

step "zan self update $*"
run self update "$@"
expect "Updated zan from $from to $to"
check_version "$to"

step "zan self update again"
run self update "$@"
expect "zan $to is up to date"
check_version "$to"

step "zan self uninstall with zan $to"
run self uninstall
[ ! -e "$bin/zan" ] || fail "zan is still there"
for name in $proxies; do
    [ ! -e "$bin/$name" ] || fail "$name is still there"
done
[ ! -e "$receipt" ] || fail "the receipt is still there"

printf '\nzan %s updated itself to %s.\n' "$from" "$to" >&2
