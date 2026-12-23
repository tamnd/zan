#!/usr/bin/env bash
# Install a Lean release from a mirror on the loopback interface, and check
# that zan refuses three wrong archives.
#
# usage: mirror-install.sh ZAN TAG RELEASE DIR
#
# ZAN is the path of zan, TAG is for example v4.37.1, RELEASE is the
# .tar.zst of this release for x86_64 Linux, and DIR is an empty directory.
# All paths are absolute. Run it in a network namespace with no other
# interface, for example with `sudo unshare -n`. It needs curl, ip, python3,
# strace and zstd.
set -euo pipefail

zan="$1"
tag="$2"
release="$3"
dir="$4"

toolchain="leanprover/lean4:${tag}"
top="lean-${tag#v}-linux"
mirror="http://127.0.0.1:8000/lean"
served="${dir}/www/lean/leanprover/lean4/${tag}/${top}.tar.zst"

fail() {
  echo "::error::$1"
  exit 1
}

# Run a command and add its connect calls to connect.log.
traced() {
  strace -f -A -e trace=connect -e signal=none -o "${dir}/connect.log" "$@"
}

# Install into an empty cache. The output goes to out.log and to the screen.
install() {
  rm -rf "${ZAN_CACHE_DIR}"
  traced "${zan}" toolchain install "${toolchain}" --mirror "toolchains=${mirror}" 2>&1 \
    | tee "${dir}/out.log"
}

# The install must fail and leave no toolchain. $1 says what the mirror has.
refuse() {
  if install; then
    fail "zan installed $1"
  fi
  # A crash, or an error of strace, is not a refusal.
  grep -q '^error\[Z' "${dir}/out.log" || fail "zan gave no error for $1"
  if find "${ZAN_CACHE_DIR}/toolchains-v1" -path '*/bin/lean' | grep .; then
    fail "zan left files of $1"
  fi
}

ip link set lo up
mkdir -p "${dir}/home" "${dir}/project" "${dir}/bin" "$(dirname "${served}")"
export HOME="${dir}/home" ZAN_HOME="${dir}/data" ZAN_CACHE_DIR="${dir}/cache" ZAN_CONFIG_DIR="${dir}/config"

python3 -u -m http.server 8000 --bind 127.0.0.1 --directory "${dir}/www" > "${dir}/server.log" 2>&1 &
server=$!
trap 'kill "${server}"' EXIT
curl -sS --retry 20 --retry-delay 1 --retry-connrefused -o /dev/null http://127.0.0.1:8000/
if curl -sS -m 5 -o /dev/null https://github.com; then
  fail "this shell can reach github.com, so the test proves nothing"
fi

echo "== install from the mirror"
cp "${release}" "${served}"
install
"${zan}" toolchain list
lean=("${ZAN_CACHE_DIR}"/toolchains-v1/*/bin/lean)
"${lean[0]}" --version

echo "== the lean proxy installs from the mirror"
rm -rf "${ZAN_CACHE_DIR}"
cp "${zan}" "${dir}/bin/lean"
echo "${toolchain}" > "${dir}/project/lean-toolchain"
echo '#eval 6 * 7' > "${dir}/project/A.lean"
answer="$(cd "${dir}/project" && ZAN_MIRROR="toolchains=${mirror}" traced "${dir}/bin/lean" A.lean)"
echo "${answer}"
[ "${answer}" = 42 ] || fail "lean did not print 42"

echo "== one changed byte"
python3 - "${served}" <<'PY'
import os, sys

with open(sys.argv[1], "r+b") as f:
    middle = os.path.getsize(sys.argv[1]) // 2
    f.seek(middle)
    byte = f.read(1)[0]
    f.seek(middle)
    f.write(bytes([byte ^ 1]))
PY
refuse "an archive with a changed byte"

echo "== a longer archive"
# An empty skippable frame after the last frame. zstd still reads the file.
cp "${release}" "${served}"
printf '\x50\x2a\x4d\x18\x00\x00\x00\x00' >> "${served}"
zstd -qt "${served}"
refuse "a longer archive"
grep -F "larger than the expected" "${dir}/out.log" || fail "the error does not name the size"

echo "== a valid archive of the same size with other files"
# A small tar archive, and then a skippable frame that fills the file to the
# size of the release. zstd and tar accept it, so only the SHA-256 is wrong.
mkdir -p "${dir}/other/${top}/bin"
printf '#!/bin/sh\necho wrong\n' > "${dir}/other/${top}/bin/lean"
chmod +x "${dir}/other/${top}/bin/lean"
tar -C "${dir}/other" -cf - "${top}" | zstd -q -f -o "${served}"
python3 - "${served}" "${release}" <<'PY'
import os, struct, sys

rest = os.path.getsize(sys.argv[2]) - os.path.getsize(sys.argv[1]) - 8
with open(sys.argv[1], "ab") as f:
    f.write(struct.pack("<II", 0x184D2A50, rest))
    f.truncate(f.tell() + rest)
PY
[ "$(stat -c %s "${served}")" = "$(stat -c %s "${release}")" ] || fail "the size is not the same"
zstd -qt "${served}"
zstd -qdc "${served}" | tar -tf - > "${dir}/files.txt"
grep -qx "${top}/bin/lean" "${dir}/files.txt" || fail "the archive is not valid"
refuse "an archive with a wrong SHA-256"
for file in "${served}" "${release}"; do
  sum="$(sha256sum "${file}" | cut -d ' ' -f 1)"
  grep -F "SHA-256" "${dir}/out.log" | grep -F "${sum}" || fail "the error does not name the SHA-256 ${sum}"
done

echo "== requests to the mirror"
grep -F '"GET ' "${dir}/server.log"

echo "== connect calls"
# A Unix socket is on this machine, so only the internet addresses count.
grep -oE '[{]sa_family=AF_INET[^}]*[}]' "${dir}/connect.log" | sort | uniq -c | tee "${dir}/addresses.txt"
if grep -vF '{sa_family=AF_INET, sin_port=htons(8000), sin_addr=inet_addr("127.0.0.1")}' "${dir}/addresses.txt"; then
  fail "zan tried to connect to another address"
fi
