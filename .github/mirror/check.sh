#!/usr/bin/env bash
# Make and build a project on Mathlib as a user who can reach nothing but the
# mirror of nginx.conf, on Ubuntu.
#
# usage: check.sh ZAN MATHLIB DIR
#
# ZAN is a zan binary, MATHLIB a tag of Mathlib, and DIR an absolute path
# that does not exist. The script installs nginx.conf, makes the user
# `closed`, and rejects each connection of this user that leaves the machine.
set -euo pipefail

zan="$1"
mathlib="$2"
dir="$3"
here="$(cd "$(dirname "$0")" && pwd)"
log=/var/log/nginx/mirror.log

fail() {
  echo "::error::$1"
  exit 1
}

# Show what nginx did when a step fails.
at_exit() {
  local status=$?
  [ "${status}" -eq 0 ] || sudo tail -n 20 "${log}" /var/log/nginx/error.log || true
}
trap at_exit EXIT

sudo mkdir -p /var/cache/nginx
sudo cp "${here}/nginx.conf" /etc/nginx/conf.d/lean-mirror.conf
sudo tee /etc/nginx/conf.d/00-log.conf > /dev/null << 'CONF'
log_format mirror '$status $upstream_cache_status $request_method $uri';
access_log /var/log/nginx/mirror.log mirror;
CONF
sudo nginx -t
sudo systemctl restart nginx

sudo useradd --create-home closed
for tables in iptables ip6tables; do
  sudo "${tables}" -A OUTPUT -m owner --uid-owner closed ! -o lo -j REJECT
done
sudo mkdir "${dir}"
sudo cp "${zan}" "${dir}/zan"
sudo chown -R closed "${dir}"
sudo chmod 755 "${dir}" "${dir}/zan"

mirror=http://127.0.0.1:8080
mirrors="toolchains=${mirror}/toolchains;reservoir=${mirror}/reservoir"
mirrors+=";mathlib-cache=${mirror}/mathlib;https://github.com=${mirror}/github"

# Run a command as `closed`. $1 is the store and $2 the directory.
as_closed() {
  local store="$1" where="$2"
  shift 2
  sudo -u closed env -i HOME=/home/closed PATH="${dir}:/usr/bin:/bin" \
    ZAN_CACHE_DIR="${dir}/${store}" ZAN_MIRROR="${mirrors}" \
    bash -c 'cd "$1" && shift && "$@"' bash "${where}" "$@"
}

# The number of answers in the log that match $1.
count() {
  sudo grep -cE "$1" "${log}" || true
}

echo "== The user reaches the mirror only"
for url in https://github.com https://cache.mathlib.org https://releases.lean-lang.org; do
  if as_closed store "${dir}" curl -sS -m 20 -o /dev/null "${url}"; then
    fail "the user can reach ${url}"
  fi
done
as_closed store "${dir}" zan doctor --network | tee "${RUNNER_TEMP:-/tmp}/doctor" || true
if grep -F "newest release of zan" "${RUNNER_TEMP:-/tmp}/doctor"; then
  fail "the mirror does not give the newest release of zan"
fi
[ "$(count '^302 .* GET /github/tamnd/zan/releases/latest$')" -gt 0 ] || fail "zan did not ask for its newest release"

echo "== A project on Mathlib"
as_closed store "${dir}" zan new use "--mathlib=${mathlib}"
use="${dir}/use"
as_closed store "${use}" bash -c 'printf "import Mathlib.Data.Nat.Factorial.Basic\n\nexample : Nat.factorial 3 = 6 := rfl\n" > Use/Basic.lean'
as_closed store "${use}" zan build
as_closed store "${use}" zan build | tee "${RUNNER_TEMP:-/tmp}/again"
# Lake repeats the warnings of the linters here, so there is no "Up to date".
if grep -F "Built" "${RUNNER_TEMP:-/tmp}/again"; then
  fail "the second build has work"
fi
echo "The mirror gave $(count '^200 [A-Z]+ GET /mathlib/.+/f/') files of Mathlib"

echo "== A package from Reservoir"
as_closed store "${dir}" zan new hello
as_closed store "${dir}/hello" zan add batteries
as_closed store "${dir}/hello" zan tree
[ "$(count '^200 [A-Z]+ GET /reservoir/')" -gt 0 ] || fail "no request for Reservoir"

echo "== Another computer: an empty store, and the mirror has the files"
as_closed second "${dir}" bash -c 'mkdir again && tar -C use --exclude=./.lake -cf - . | tar -C again -xf -'
sudo rm -rf "${dir}/store" "${use}"
sudo truncate -s 0 "${log}"
as_closed second "${dir}/again" zan sync
as_closed second "${dir}/again" zan build
sudo cut -d ' ' -f 1-3 "${log}" | sort | uniq -c
miss="$(count '^200 (MISS|EXPIRED) GET /(mathlib/.+/f|toolchains)/')"
hit="$(count '^200 HIT GET /(mathlib/.+/f|toolchains)/')"
echo "From the disk of the mirror: ${hit} files, from the internet: ${miss}"
[ "${hit}" -gt 1000 ] || fail "the mirror did not give the files of Mathlib"
[ "${miss}" -eq 0 ] || fail "the mirror asked the internet again"
sudo du -sh /var/cache/nginx/lean
