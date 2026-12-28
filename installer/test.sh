#!/bin/sh
# Test install.sh with a real release, and remove the install with a zan
# binary from this tree. CI runs it on Linux and macOS:
#
#   sh installer/test.sh 0.0.2 target/debug/zan
#
# The test uses a new HOME in a temporary directory, so it does not change
# the profiles of the user that runs it. ZAN_INSTALLER_DOWNLOAD_URL can point
# it at a mirror.

set -eu

[ $# = 2 ] || {
    echo "usage: sh installer/test.sh <version> <zan binary>" >&2
    exit 2
}
version="$1"
pr_zan="$(cd "$(dirname "$2")" && pwd)/$(basename "$2")"
installer="$(cd "$(dirname "$0")" && pwd)/install.sh"
[ -x "$pr_zan" ] || {
    echo "$pr_zan is not a program" >&2
    exit 2
}

work="$(mktemp -d 2> /dev/null || mktemp -d -t zan-test)"
trap 'rm -rf "$work"' EXIT
unset ZAN_HOME ZAN_INSTALL_DIR ZAN_NO_MODIFY_PATH ZAN_UNMANAGED_INSTALL ZAN_VERSION \
    XDG_DATA_HOME XDG_CONFIG_HOME XDG_BIN_HOME ZDOTDIR ELAN_HOME
HOME="$work/home"
export HOME
mkdir -p "$HOME/.config/fish"
printf 'alias ll="ls -l"\n' > "$HOME/.bashrc"
# An empty profile of the user. zan self uninstall must keep it.
: > "$HOME/.zshenv"
bin="$HOME/.local/bin"
receipt="$HOME/.local/share/zan/receipt.json"
fish_file="$HOME/.config/fish/conf.d/zan.fish"
# This machine has no elan, so zan also makes `elan`.
proxies="zanx lean lake leanc leanmake leanchecker lean-beam lean-beam-mcp elan"
plain_path="$PATH"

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

edit_count() {
    grep -c '"kind"' "$receipt" || true
}

check_install() {
    [ -x "$bin/zan" ] || fail "no $bin/zan"
    got="$("$bin/zan" --version)"
    case "$got" in
        "zan $version" | "zan $version "*) ;;
        *) fail "zan --version says: $got" ;;
    esac
    for name in $proxies; do
        [ "$(inode "$bin/$name")" = "$(inode "$bin/zan")" ] || fail "$name is not a hard link to zan"
    done
    [ -f "$receipt" ] || fail "no receipt"
    for file in "$HOME/.profile" "$HOME/.bashrc" "$HOME/.zshenv"; do
        grep -q "# zan\$" "$file" || fail "$file has no PATH line"
        grep -Fq "$file" "$receipt" || fail "the receipt does not list $file"
    done
    # install.sh made .profile, and the other profiles were there before.
    grep -F "\"$HOME/.profile\"" "$receipt" | grep -Fq '"created": true' ||
        fail "the receipt does not say that install.sh made .profile"
    if grep -F "\"$HOME/.zshenv\"" "$receipt" | grep -Fq '"created"'; then
        fail "the receipt says that install.sh made .zshenv"
    fi
    grep -Fq "$fish_file" "$receipt" || fail "the receipt does not list $fish_file"
}

step "A cut download runs nothing"
size="$(wc -c < "$installer")"
for keep in 2000 $((size / 2)) $((size - 20)); do
    head -c "$keep" "$installer" | PATH="$plain_path" sh -s -- --version "$version" > /dev/null 2>&1 || true
    [ ! -e "$HOME/.local" ] || fail "the first $keep bytes of install.sh changed $HOME"
done

step "Install zan $version through a pipe"
PATH="$plain_path" sh -s -- --version "$version" < "$installer"
check_install
edits="$(edit_count)"
[ "$edits" -ge 3 ] || fail "the receipt has $edits path edits"

step "Install again with $bin on PATH"
PATH="$bin:$plain_path" sh "$installer" --version "$version"
check_install
[ "$(edit_count)" = "$edits" ] || fail "the receipt lost path edits: $(edit_count) of $edits"

step "Install again in a shell without the new PATH"
PATH="$plain_path" sh "$installer" --version "$version" 2> "$work/log"
cat "$work/log" >&2
grep -q "Open a new shell" "$work/log" || fail "install.sh does not say to open a new shell"
if grep -q "is not on PATH" "$work/log"; then
    fail "install.sh says that $bin is not on PATH"
fi
check_install
[ "$(edit_count)" = "$edits" ] || fail "the receipt lost path edits: $(edit_count) of $edits"

step "Put the zan of this tree in place of zan $version"
# zan $version has no `self uninstall`. This does what `zan self update` does.
cp "$pr_zan" "$bin/.zan-test"
mv -f "$bin/.zan-test" "$bin/zan"
for name in $proxies; do
    ln -f "$bin/zan" "$bin/$name"
done

step "zan self uninstall"
"$bin/zan" self uninstall
[ ! -e "$bin/zan" ] || fail "zan is still there"
for name in $proxies; do
    [ ! -e "$bin/$name" ] || fail "$name is still there"
done
[ ! -e "$receipt" ] || fail "the receipt is still there"
[ ! -e "$fish_file" ] || fail "$fish_file is still there"
for file in "$HOME/.profile" "$HOME/.bashrc" "$HOME/.zshenv"; do
    if [ -f "$file" ] && grep -q "# zan\$" "$file"; then
        fail "$file still has a PATH line: $(grep "# zan\$" "$file")"
    fi
done
grep -Fxq 'alias ll="ls -l"' "$HOME/.bashrc" || fail "the line of the user in .bashrc is gone"
[ ! -e "$HOME/.profile" ] || fail "the .profile that install.sh made is still there"
[ -f "$HOME/.zshenv" ] || fail "the empty .zshenv of the user is gone"
[ ! -s "$HOME/.zshenv" ] || fail ".zshenv is not empty: $(cat "$HOME/.zshenv")"

step "Install next to an elan"
# With `~/.elan`, and with an `elan` in another directory on PATH, zan makes
# no `elan` and does not change the one that is there.
for elan_dir in "$HOME/.elan/bin" "$work/other"; do
    mkdir -p "$elan_dir"
    printf '#!/bin/sh\necho elan\n' > "$elan_dir/elan"
    chmod 755 "$elan_dir/elan"
    cp -p "$elan_dir/elan" "$work/elan"
    PATH="$elan_dir:$plain_path" sh "$installer" --version "$version" --no-modify-path 2> "$work/log"
    cat "$work/log" >&2
    # shellcheck disable=SC2016
    grep -Fxq 'VS Code keeps using elan. To use zan in VS Code, run `zan self install --as-elan`.' "$work/log" ||
        fail "install.sh does not say that VS Code uses elan"
    [ -x "$bin/lean" ] || fail "no $bin/lean"
    [ ! -e "$bin/elan" ] || fail "install.sh made $bin/elan next to $elan_dir/elan"
    if grep -Fq '"elan"' "$receipt"; then
        fail "the receipt lists elan"
    fi
    cp "$receipt" "$work/receipt.json"
    cp "$pr_zan" "$bin/zan"
    for name in $proxies; do
        [ "$name" = elan ] || ln -f "$bin/zan" "$bin/$name"
    done
    PATH="$elan_dir:$plain_path" "$bin/zan" self uninstall
    [ ! -e "$bin/lean" ] || fail "lean is still there"
    cmp "$work/elan" "$elan_dir/elan" || fail "zan changed $elan_dir/elan"
    rm -rf "$HOME/.elan" "$work/other"
done

step "Start a server with the zan of this tree"
# The releases before 0.0.11 have no takeover, so a server on this machine
# gives an archive with the zan of this tree.
target="$(sed -n 's/.*"target": "\(.*\)".*/\1/p' "$work/receipt.json")"
tree_version="$("$pr_zan" --version | awk '{print $2}')"
mirror="$work/mirror"
mkdir -p "$work/zan-$target" "$mirror/v$tree_version"
cp "$pr_zan" "$work/zan-$target/zan"
tar -czf "$mirror/v$tree_version/zan-$target.tar.gz" -C "$work" "zan-$target"
(cd "$mirror/v$tree_version" && { sha256sum -- *.tar.gz 2> /dev/null || shasum -a 256 -- *.tar.gz; } > sha256.sum)
python3 -u -m http.server --bind 127.0.0.1 --directory "$mirror" 0 > "$work/server" 2> /dev/null &
server=$!
trap 'kill "$server" 2> /dev/null || true; rm -rf "$work"' EXIT
port=""
for _ in 1 2 3 4 5 6 7 8 9 10; do
    port="$(sed -n 's/.* port \([0-9]*\) .*/\1/p' "$work/server")"
    [ -z "$port" ] || break
    sleep 1
done
[ -n "$port" ] || fail "the server did not start"

step "Install from the copy of the release"
# The first address has no files, as if GitHub did not answer.
copy="http://127.0.0.1:$port"
use_copy() {
    sed -e "s|^DEFAULT_DOWNLOAD_URL=.*|DEFAULT_DOWNLOAD_URL=\"$copy/none\"|" \
        -e "s|^DEFAULT_MIRROR_URL=.*|DEFAULT_MIRROR_URL=\"$copy\"|"
}
stamp="$(dirname "$installer")/stamp.sh"
sums="$mirror/v$tree_version/sha256.sum"
sh "$stamp" "$installer" "$tree_version" "$sums" | use_copy > "$work/stamped.sh"
copy_home="$work/copy-home"
mkdir "$copy_home"
HOME="$copy_home" PATH="$plain_path" sh "$work/stamped.sh" --no-modify-path 2> "$work/log" ||
    fail "install.sh did not use the copy: $(cat "$work/log")"
cat "$work/log" >&2
cmp "$pr_zan" "$copy_home/.local/bin/zan" || fail "install.sh did not install the zan of the copy"
if grep -Fq download_url "$copy_home/.local/share/zan/receipt.json"; then
    fail "the receipt names the copy of the release"
fi
# Without its own checksums, or with other ones, install.sh installs nothing.
rm -rf "$copy_home"
mkdir "$copy_home"
use_copy < "$installer" > "$work/plain.sh"
sed 's/^[0-9a-f]\{8\}/00000000/' "$sums" > "$work/other.sum"
sh "$stamp" "$installer" "$tree_version" "$work/other.sum" | use_copy > "$work/other.sh"
for script in plain other; do
    if HOME="$copy_home" PATH="$plain_path" sh "$work/$script.sh" --version "$tree_version" 2> "$work/log"; then
        fail "$script.sh installed a zan that it cannot check"
    fi
    cat "$work/log" >&2
    [ -z "$(ls -A "$copy_home")" ] || fail "$script.sh changed $copy_home"
done
grep -Fq "but the release says 00000000" "$work/log" || fail "other.sh did not compare the checksum"

step "Install with --as-elan"
elan_bin="$HOME/.elan/bin"
mkdir -p "$elan_bin"
printf '#!/bin/sh\necho elan\n' > "$elan_bin/elan"
chmod 755 "$elan_bin/elan"
ln "$elan_bin/elan" "$elan_bin/lean"
cp -p "$elan_bin/elan" "$work/elan"
for args in --as-elan ""; do
    # The second run has no option. It links the names to the new zan.
    PATH="$elan_bin:$plain_path" ZAN_INSTALLER_DOWNLOAD_URL="http://127.0.0.1:$port" \
        sh "$installer" --version "$tree_version" --no-modify-path ${args:+"$args"} 2> "$work/log"
    cat "$work/log" >&2
    if grep -Fq "VS Code keeps using elan" "$work/log"; then
        fail "install.sh says that VS Code uses elan"
    fi
    for name in elan lean lake; do
        cmp "$bin/zan" "$elan_bin/$name" || fail "$elan_bin/$name is not zan"
    done
    case "$("$elan_bin/elan" --version)" in
        "elan "*) ;;
        *) fail "$elan_bin/elan does not run as elan" ;;
    esac
done
PATH="$elan_bin:$plain_path" "$bin/zan" self uninstall
[ ! -e "$bin/zan" ] || fail "zan is still there"
for name in elan lean; do
    cmp "$work/elan" "$elan_bin/$name" || fail "$elan_bin/$name is not the file of elan"
done
[ "$(ls -A "$HOME/.elan")" = bin ] || fail "files of zan are left in ~/.elan: $(ls -A "$HOME/.elan")"
# shellcheck disable=SC2012
[ "$(ls -A "$elan_bin" | tr '\n' ' ')" = "elan lean " ] || fail "files of zan are left in $elan_bin: $(ls -A "$elan_bin")"

printf '\nAll installer checks passed.\n' >&2
