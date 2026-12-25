#!/usr/bin/env bash
# Open the project of make.sh with its bundle, as on a new computer with no
# network.
#
# Usage: receive.sh DIR WORK [ZAN]
#
# DIR is the output directory of make.sh. WORK is a directory that does not
# exist. It gets the home directory of the new computer, so zan, git and Lake
# find nothing from before. The caller has cut the network, and this script
# fails if it finds one.
#
# ZAN is the zan to use. Without it, the script takes the one in the bundle.
set -euo pipefail

bundle=$(cd "$1" && pwd)/course.zanpack
project=$(cd "$1" && pwd)/project.tar
id=$(cat "$1/id")
kind=$(cat "$1/kind")
mkdir "$2"
work=$(cd "$2" && pwd)
zan=${3:-}

fails() {
  if "$@" > /dev/null 2>&1; then
    echo "this must fail here, but it did not: $*" >&2
    exit 1
  fi
}

# A home directory with nothing in it.
new_home() {
  mkdir "${work}/$1"
  local home=${work}/$1
  if [ "${system}" = windows ]; then home=$(cygpath -w "${home}"); fi
  export HOME=${home} USERPROFILE=${home} APPDATA=${home} LOCALAPPDATA=${home}
}

exe=
tar=tar
case "$(uname -s)" in
Linux) system=linux platform=linux-x86_64 ;;
Darwin) system=macos platform=macos-aarch64 ;;
*)
  system=windows platform=windows-x86_64 exe=.exe
  # The one that each Windows has, and not the one of Git Bash.
  tar=$(cygpath "${SYSTEMROOT}")/System32/tar.exe
  bundle=$(cygpath -w "${bundle}")
  ;;
esac

# The computer has no Lean, and no zan of its own.
for program in zan elan lean lake leantar; do
  fails command -v "${program}"
done
unset "${!ZAN_@}" "${!ELAN_@}" "${!LAKE_@}" "${!LEAN_@}" "${!XDG_@}" "${!MATHLIB_@}"

# Take zan out of the bundle, as the help of `zan pack` says.
mkdir "${work}/bin"
cd "${work}/bin"
"${tar}" -xf "${bundle}" "zan/${platform}/zan${exe}"
"./zan/${platform}/zan${exe}" --version
zan=${zan:-${work}/bin/zan/${platform}/zan${exe}}
"${zan}" --version

# No name, no address, and nothing for git and for zan.
new_home probe
fails curl -sS --max-time 20 https://github.com
fails curl -sSk --max-time 20 https://1.1.1.1
fails git ls-remote https://github.com/leanprover/lean4 HEAD
fails "${zan}" toolchain install leanprover/lean4:v4.36.0
echo 'The network is off.'

# Not `-f`: the tar of Git Bash takes `D:` for the name of a computer.
tar -x -C "${work}" < "${project}"
cd "${work}/demo"
if [ -e .lake ]; then
  echo 'the project has build files' >&2
  exit 1
fi
fails "${zan}" sync --offline

new_home home
time "${zan}" --json pack import "${bundle}" > "${work}/import.json"
jq -c 'select(.type == "pack.imported")' "${work}/import.json"
[ "$(jq -r 'select(.type == "pack.imported").id' "${work}/import.json" | tr -d '\r')" = "${id}" ]

time "${zan}" sync --offline
time "${zan}" build 2>&1 | tee "${work}/build.log"

# Lake compiled the module that imports the package, and with the build files
# of Mathlib in the bundle, no module of a package.
test -s .lake/build/lib/lean/Demo/Main.olean
grep -oE 'Built [^ ]+' "${work}/build.log" | tr -d '\r' | sort -u > "${work}/built"
grep -qx 'Built Demo.Main' "${work}/built"
if [ "${kind}" = mathlib ]; then
  if grep -vE '^Built Demo(\.|$)' "${work}/built"; then
    echo 'Lake compiled these modules, and the bundle must have their build files' >&2
    exit 1
  fi
  echo 'Lake compiled 0 modules of the packages.'
fi

# A second import finds all of the bundle in the store.
"${zan}" --json pack import "${bundle}" |
  jq -e 'select(.type == "pack.imported") | .git_new == 0 and .mathlib_new == 0'
