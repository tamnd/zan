#!/bin/sh
# The installer of zan for Linux and macOS.
#
#   curl -LsSf https://zan.tamnd.com/install.sh | sh
#
# It downloads the zan binary for this machine from the GitHub release,
# checks its SHA-256, puts it in ~/.local/bin with the proxies (lean, lake
# and the others) as hard links, writes an install receipt and adds the
# directory to PATH in the shell profiles. `zan self update` and
# `zan self uninstall` read the receipt. Run `sh install.sh --help` for the
# options.
#
# The release workflow writes the version and the checksums of the release
# into the two lines that end with `zan-stamp`. An installer without them
# finds the newest release with the GitHub API.

set -eu

ZAN_STAMPED_VERSION="" # zan-stamp: version
ZAN_STAMPED_CHECKSUMS="" # zan-stamp: checksums

DEFAULT_DOWNLOAD_URL="https://github.com/tamnd/zan/releases/download"
DEFAULT_RELEASES_URL="https://api.github.com/repos/tamnd/zan/releases"
PROXIES="zanx lean lake leanc leanmake leanchecker lean-beam lean-beam-mcp"
# The gnu builds need this glibc version. Older systems get the musl build.
MIN_GLIBC_MINOR=35

usage() {
    cat <<'EOF'
Install zan, the Lean toolchain and package manager.

Usage: install.sh [options]

Options:
  --version <VERSION>   Install this version, for example 0.1.0
  --install-dir <DIR>   Install in DIR. The default is ~/.local/bin
  --no-modify-path      Do not change the shell profiles
  --no-proxies          Do not make the lean, lake and other proxies
  --as-elan             Also take over the `elan` name (zan self install --as-elan)
  -y, --yes             Do not ask. Put zan before elan on PATH
  -q, --quiet           Show only warnings and errors
  -h, --help            Show this help

Environment:
  ZAN_INSTALL_DIR             The install directory
  ZAN_NO_MODIFY_PATH=1        The same as --no-modify-path
  ZAN_UNMANAGED_INSTALL=<DIR> Install only the binary in DIR, with no receipt
                              and no PATH changes, for CI and containers
  ZAN_INSTALLER_DOWNLOAD_URL  A mirror with one directory for each release tag
  ZAN_HOME                    The data directory of zan, for the receipt
EOF
}

quiet=0
say() {
    if [ "$quiet" = 0 ]; then
        printf '%s\n' "$*" >&2
    fi
}

warn() {
    printf 'warning: %s\n' "$*" >&2
}

die() {
    printf 'error: %s\n' "$*" >&2
    exit 1
}

has() {
    command -v "$1" > /dev/null 2>&1
}

# The version, the install directory and the flags.
version="${ZAN_VERSION:-}"
install_dir=""
modify_path=1
proxies=1
as_elan=0
assume_yes=0

while [ $# -gt 0 ]; do
    case "$1" in
        --version)
            [ $# -ge 2 ] || die "--version needs a value"
            version="$2"
            shift 2
            ;;
        --version=*)
            version="${1#--version=}"
            shift
            ;;
        --install-dir)
            [ $# -ge 2 ] || die "--install-dir needs a value"
            install_dir="$2"
            shift 2
            ;;
        --install-dir=*)
            install_dir="${1#--install-dir=}"
            shift
            ;;
        --no-modify-path)
            modify_path=0
            shift
            ;;
        --no-proxies)
            proxies=0
            shift
            ;;
        --as-elan)
            as_elan=1
            shift
            ;;
        -y | --yes)
            assume_yes=1
            shift
            ;;
        -q | --quiet)
            quiet=1
            shift
            ;;
        -h | --help)
            usage
            exit 0
            ;;
        *)
            die "unknown option \`$1\`. Run with --help to see the options"
            ;;
    esac
done

version="${version#v}"
if [ "${ZAN_NO_MODIFY_PATH:-}" = 1 ]; then
    modify_path=0
fi
unmanaged=0
if [ -n "${ZAN_UNMANAGED_INSTALL:-}" ]; then
    unmanaged=1
    modify_path=0
    install_dir="$ZAN_UNMANAGED_INSTALL"
fi

[ -n "${HOME:-}" ] || die "HOME is not set"

# Find the target triple of this machine.
detect_target() {
    os="$(uname -s)"
    arch="$(uname -m)"
    case "$arch" in
        x86_64 | amd64) arch=x86_64 ;;
        aarch64 | arm64) arch=aarch64 ;;
        *) die "zan has no build for the $arch processor. Build it from source with \`cargo install --locked zan\`" ;;
    esac
    case "$os" in
        Darwin)
            # A shell under Rosetta sees x86_64 on an Apple processor.
            if [ "$arch" = x86_64 ] && [ "$(sysctl -n sysctl.proc_translated 2> /dev/null || true)" = 1 ]; then
                arch=aarch64
            fi
            echo "$arch-apple-darwin"
            ;;
        Linux)
            echo "$arch-unknown-linux-$(detect_libc)"
            ;;
        MINGW* | MSYS* | CYGWIN* | Windows_NT)
            die "on Windows, use install.ps1: powershell -ExecutionPolicy ByPass -c \"irm https://zan.tamnd.com/install.ps1 | iex\""
            ;;
        *)
            die "zan has no build for $os. Build it from source with \`cargo install --locked zan\`"
            ;;
    esac
}

# Print musl or gnu. A glibc that is older than the gnu build needs gives musl.
detect_libc() {
    if ls /lib/ld-musl-* > /dev/null 2>&1; then
        echo musl
        return
    fi
    ldd_out="$(ldd --version 2>&1 || true)"
    case "$ldd_out" in
        *musl*)
            echo musl
            return
            ;;
    esac
    minor="$(printf '%s\n' "$ldd_out" | head -n 1 | sed -n 's/.* 2\.\([0-9][0-9]*\).*/\1/p')"
    if [ -n "$minor" ] && [ "$minor" -ge "$MIN_GLIBC_MINOR" ]; then
        echo gnu
    else
        echo musl
    fi
}

# download URL FILE
download() {
    proto="=https"
    case "$1" in
        http://*) proto="=http,https" ;;
    esac
    if has curl; then
        curl --proto "$proto" --tlsv1.2 -fsSL --retry 3 -o "$2" "$1"
    elif has wget; then
        wget -q -O "$2" "$1"
    else
        die "zan needs curl or wget to download the release"
    fi
}

sha256_of() {
    if has sha256sum; then
        sha256sum "$1" | awk '{print $1}'
    elif has shasum; then
        shasum -a 256 "$1" | awk '{print $1}'
    elif has openssl; then
        openssl dgst -sha256 "$1" | awk '{print $NF}'
    else
        die "zan needs sha256sum, shasum or openssl to check the download"
    fi
}

# Print the newest release version that is not a pre-release.
latest_version() {
    list="$tmp/releases.json"
    download "${ZAN_RELEASES_URL:-$DEFAULT_RELEASES_URL}?per_page=100" "$list" ||
        die "cannot get the list of zan releases. Use --version to pick a version"
    # Each release object has "tag_name" before "draft". A tag with a
    # pre-release part, such as v0.2.0-rc.1, does not match and is skipped.
    tr '{}' ',,' < "$list" | tr ',' '\n' |
        sed -n \
            -e 's/.*"tag_name"[[:space:]]*:[[:space:]]*"v\([0-9][0-9]*\.[0-9][0-9]*\.[0-9][0-9]*\)".*/tag \1/p' \
            -e 's/.*"tag_name"[[:space:]]*:.*/tag -/p' \
            -e 's/.*"draft"[[:space:]]*:[[:space:]]*true.*/draft/p' |
        awk '
            function take() {
                if (tag == "-" || draft) return
                split(tag, p, ".")
                n = p[1] * 1000000 + p[2] * 1000 + p[3]
                if (n > best) { best = n; v = tag }
            }
            $1 == "tag" { if (tag != "") take(); tag = $2; draft = 0; next }
            $1 == "draft" { draft = 1 }
            END { if (tag != "") take(); if (v != "") print v }
        '
}

# Show a path with ~ for the home directory.
show() {
    case "$1" in
        "$HOME"/*) printf '%s/%s' '~' "${1#"$HOME"/}" ;;
        *) printf '%s' "$1" ;;
    esac
}

json_string() {
    printf '"%s"' "$(printf '%s' "$1" | sed -e 's/\\/\\\\/g' -e 's/"/\\"/g')"
}

# Tell if FILE is the zan binary that we install over: a hard link to it,
# or a symlink to it.
is_zan_link() {
    if [ -L "$1" ]; then
        case "$(readlink "$1")" in
            zan | "$install_dir/zan") return 0 ;;
            *) return 1 ;;
        esac
    fi
    # `ls -i` gives the inode. `test -ef` does the same, but POSIX does not
    # define it.
    # shellcheck disable=SC2012
    [ -f "$1" ] && [ -f "$install_dir/zan" ] &&
        [ "$(ls -id "$1" | awk '{print $1}')" = "$(ls -id "$install_dir/zan" | awk '{print $1}')" ]
}

target="$(detect_target)"
archive="zan-$target.tar.gz"
base="${ZAN_INSTALLER_DOWNLOAD_URL:-$DEFAULT_DOWNLOAD_URL}"
base="${base%/}"
case "$base" in
    http://*) warn "the download URL $base does not use HTTPS" ;;
esac

tmp="$(mktemp -d 2> /dev/null || mktemp -d -t zan)"
cleanup() {
    rm -rf "$tmp"
}
trap cleanup EXIT
trap 'exit 1' HUP INT TERM

if [ -z "$version" ]; then
    if [ -n "$ZAN_STAMPED_VERSION" ]; then
        version="$ZAN_STAMPED_VERSION"
    else
        version="$(latest_version)"
        [ -n "$version" ] || die "the list of zan releases has no release"
    fi
fi

say "Installing zan $version ($target)"
download "$base/v$version/$archive" "$tmp/$archive" ||
    die "cannot download $base/v$version/$archive. Check that zan $version exists"

if [ "$version" = "$ZAN_STAMPED_VERSION" ] && [ -n "$ZAN_STAMPED_CHECKSUMS" ]; then
    printf '%s\n' "$ZAN_STAMPED_CHECKSUMS" > "$tmp/sha256.sum"
else
    download "$base/v$version/sha256.sum" "$tmp/sha256.sum" ||
        die "cannot download the checksum file of zan $version"
fi
expected="$(tr -d '\r' < "$tmp/sha256.sum" | awk -v f="$archive" '{ n = $2; sub(/^\*/, "", n); if (n == f) { print $1; exit } }')"
[ -n "$expected" ] || die "the checksum file of zan $version has no line for $archive"
actual="$(sha256_of "$tmp/$archive")"
if [ "$expected" != "$actual" ]; then
    die "$archive has SHA-256 $actual, but the release says $expected. zan installed nothing"
fi

tar -xzf "$tmp/$archive" -C "$tmp"
new="$tmp/zan-$target/zan"
[ -f "$new" ] || die "$archive has no zan-$target/zan"
chmod 755 "$new"
got="$("$new" --version 2>&1 || true)"
case "$got" in
    "zan $version" | "zan $version "*) ;;
    *) die "the new zan binary does not run on this machine: $got" ;;
esac

# Choose the install directory.
if [ -z "$install_dir" ]; then
    if [ -n "${ZAN_INSTALL_DIR:-}" ]; then
        install_dir="$ZAN_INSTALL_DIR"
    elif [ -n "${XDG_BIN_HOME:-}" ]; then
        install_dir="$XDG_BIN_HOME"
    else
        install_dir="$HOME/.local/bin"
    fi
fi
case "$install_dir" in
    /*) ;;
    *) install_dir="$(pwd)/$install_dir" ;;
esac
install_dir="${install_dir%/}"
elan_home="${ELAN_HOME:-$HOME/.elan}"
case "$install_dir/" in
    "$elan_home"/*) die "$(show "$install_dir") is a directory of elan. zan never changes the files of elan" ;;
esac
mkdir -p "$install_dir"

# Find the proxies that we may replace before the new binary changes the
# inode of zan.
our_proxies=""
if [ "$proxies" = 1 ]; then
    for name in $PROXIES; do
        if [ ! -e "$install_dir/$name" ] && [ ! -L "$install_dir/$name" ]; then
            our_proxies="$our_proxies $name"
        elif is_zan_link "$install_dir/$name"; then
            our_proxies="$our_proxies $name"
        else
            warn "zan keeps $(show "$install_dir/$name"), because it is not a link to zan"
        fi
    done
fi

cp "$new" "$install_dir/.zan-new-$$"
chmod 755 "$install_dir/.zan-new-$$"
mv -f "$install_dir/.zan-new-$$" "$install_dir/zan"

for name in $our_proxies; do
    if [ -L "$install_dir/$name" ]; then
        continue
    fi
    link="$install_dir/.zan-link-$$"
    rm -f "$link"
    ln "$install_dir/zan" "$link" 2> /dev/null || cp "$install_dir/zan" "$link"
    mv -f "$link" "$install_dir/$name"
done

if [ "$unmanaged" = 1 ]; then
    say "Installed zan $version in $(show "$install_dir")"
    exit 0
fi

# Find elan on PATH, and ask if zan goes before it.
elan_first=0
case ":$PATH:" in
    *:"$elan_home/bin":*)
        say ""
        say "elan is installed in $(show "$elan_home"). zan does not change or remove it."
        say "zan and elan both provide lean and lake, and the shell runs the first one on PATH."
        say "zan reads the toolchains of elan, so the two can live side by side."
        if [ "$modify_path" = 1 ]; then
            if [ "$assume_yes" = 1 ]; then
                elan_first=1
            elif [ -t 2 ] && { : < /dev/tty; } 2> /dev/null; then
                printf 'Put zan before elan on PATH? [Y/n] ' >&2
                answer=""
                read -r answer < /dev/tty || answer=n
                case "$answer" in
                    "" | y | Y | yes | Yes) elan_first=1 ;;
                esac
            else
                say "Run the installer with --yes to put zan before elan on PATH."
            fi
        fi
        ;;
esac

# Add the install directory to PATH in the shell profiles. Each change is
# one line that ends with "# zan", and the receipt lists it.
edits=""
add_edit() {
    if [ -n "$edits" ]; then
        edits="$edits,
"
    fi
    edits="$edits    $1"
}

case "$install_dir" in
    *[\"\$\`\\]*)
        if [ "$modify_path" = 1 ]; then
            warn "zan does not change PATH, because $install_dir has a quote, \$, \` or \\"
            modify_path=0
        fi
        ;;
esac

first_line="export PATH=\"$install_dir:\$PATH\" # zan"
guarded_line="case \":\${PATH}:\" in *:\"$install_dir\":*) ;; *) export PATH=\"$install_dir:\$PATH\" ;; esac # zan"
if [ "$elan_first" = 1 ]; then
    sh_line="$first_line"
    other_line="$guarded_line"
    fish_line="fish_add_path --move --path \"$install_dir\" # zan"
else
    sh_line="$guarded_line"
    other_line="$first_line"
    fish_line="fish_add_path --path \"$install_dir\" # zan"
fi

on_path=0
case ":$PATH:" in
    *:"$install_dir":*) on_path=1 ;;
esac

changed=""
# add_line FILE: append the line if the file does not have it yet.
add_line() {
    if [ -f "$1" ] && grep -Fxq "$sh_line" "$1"; then
        :
    else
        if [ -s "$1" ] && [ -n "$(tail -c 1 "$1")" ]; then
            printf '\n' >> "$1"
        fi
        printf '%s\n' "$sh_line" >> "$1"
        changed="$changed $(show "$1")"
    fi
    add_edit "{ \"kind\": \"line\", \"file\": $(json_string "$1"), \"line\": $(json_string "$sh_line") }"
    # A line from an earlier install in the other mode stays in the
    # receipt, so that `zan self uninstall` removes it too.
    if grep -Fxq "$other_line" "$1"; then
        add_edit "{ \"kind\": \"line\", \"file\": $(json_string "$1"), \"line\": $(json_string "$other_line") }"
    fi
}

if [ "$modify_path" = 1 ] && { [ "$on_path" = 0 ] || [ "$elan_first" = 1 ]; }; then
    add_line "$HOME/.profile"
    for rc in "$HOME/.bash_profile" "$HOME/.bash_login" "$HOME/.bashrc"; do
        if [ -f "$rc" ]; then
            add_line "$rc"
        fi
    done
    zdot="${ZDOTDIR:-$HOME}"
    if [ -f "$zdot/.zshenv" ] || has zsh; then
        add_line "$zdot/.zshenv"
    fi
    fish_dir="${XDG_CONFIG_HOME:-$HOME/.config}/fish"
    if [ -d "$fish_dir" ] || has fish; then
        mkdir -p "$fish_dir/conf.d"
        printf '%s\n' "$fish_line" > "$fish_dir/conf.d/zan.fish"
        changed="$changed $(show "$fish_dir/conf.d/zan.fish")"
        add_edit "{ \"kind\": \"file\", \"file\": $(json_string "$fish_dir/conf.d/zan.fish") }"
    fi
fi

# Write the receipt.
if [ -n "${ZAN_HOME:-}" ]; then
    zan_home="$ZAN_HOME"
elif [ -n "${XDG_DATA_HOME:-}" ] && [ "${XDG_DATA_HOME#/}" != "$XDG_DATA_HOME" ]; then
    zan_home="$XDG_DATA_HOME/zan"
else
    zan_home="$HOME/.local/share/zan"
fi
mkdir -p "$zan_home"
proxy_json=""
for name in $our_proxies; do
    proxy_json="$proxy_json${proxy_json:+, }\"$name\""
done
download_json=""
if [ -n "${ZAN_INSTALLER_DOWNLOAD_URL:-}" ]; then
    download_json="
  \"download_url\": $(json_string "$base"),"
fi
if [ -n "$edits" ]; then
    edits="
$edits
  "
fi
cat > "$zan_home/receipt.json.tmp-$$" <<EOF
{
  "schema": 1,
  "installer": "install.sh",
  "version": $(json_string "$version"),
  "target": "$target",
  "install_dir": $(json_string "$install_dir"),
  "binary": "zan",
  "proxies": [$proxy_json],$download_json
  "path_edits": [$edits]
}
EOF
mv -f "$zan_home/receipt.json.tmp-$$" "$zan_home/receipt.json"

say ""
say "Installed zan $version in $(show "$install_dir")"
if [ -n "$changed" ]; then
    say "Added $(show "$install_dir") to PATH in:$changed"
    say "Open a new shell, or run this to use zan now:"
    say "  export PATH=\"$install_dir:\$PATH\""
elif [ "$on_path" = 0 ]; then
    say "$(show "$install_dir") is not on PATH. Add it to use zan."
fi

if [ "$as_elan" = 1 ]; then
    if ! "$install_dir/zan" self install --as-elan; then
        warn "\`zan self install --as-elan\` did not work. zan is installed, and elan is not changed"
    fi
fi
