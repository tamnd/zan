#!/usr/bin/env bash
# Check the images of images/:
#
#   LEAN=v4.37.1 bash .github/images/check.sh <lean image> <mathlib image>
#
# Each container has no network, a read-only file system and another user than
# root. Only /tmp and the project are writable.
set -euo pipefail

lean="$1"
mathlib="$2"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

step() { printf '\n== %s\n' "$*"; }

faults=0

# Say what is wrong and go on, so that one run shows all faults.
fault() {
    echo "FAULT: $*"
    faults=$((faults + 1))
}

# must WHAT COMMAND...: the command must succeed.
must() {
    what="$1"
    shift
    "$@" || fault "$what"
}

run() {
    image="$1"
    shift
    docker run --rm --read-only --network none --user "$(id -u):$(id -g)" \
        --tmpfs /tmp -v "$PWD:/work" "$image" "$@"
}

step "an executable with only Lean"
mkdir "$work/hello"
cd "$work/hello"
run "$lean" lean --version
cat > lakefile.toml <<'TOML'
name = "hello"
defaultTargets = ["hello"]

[[lean_exe]]
name = "hello"
root = "Main"
TOML
echo "leanprover/lean4:${LEAN:?}" > lean-toolchain
echo 'def main : IO Unit := IO.println "Hello, world!"' > Main.lean
run "$lean" lake build
must "the executable prints its text" test "$(run "$lean" lake exe hello)" = "Hello, world!"

step "a project that uses Mathlib"
mkdir "$work/math"
cd "$work/math"
run "$mathlib" sh -c 'cp /opt/mathlib/lakefile.toml /opt/mathlib/lean-toolchain /opt/mathlib/lake-manifest.json /work/'
cat > Work.lean <<'LEAN'
import Mathlib

theorem two_le_prime {p : ℕ} (h : p.Prime) : 2 ≤ p := h.two_le

example (a b : ℝ) : (a + b) ^ 2 = a ^ 2 + 2 * a * b + b ^ 2 := by ring
LEAN
must "zan sync" run "$mathlib" zan sync
must "zan sync --check" run "$mathlib" zan sync --check
must "zan plan" run "$mathlib" zan plan
must "zan build" run "$mathlib" zan build
find .lake -maxdepth 5
must "the build made Work.olean" test -f .lake/build/lib/lean/Work.olean
if [ -e .lake/packages ]; then
    fault "the project has its own .lake/packages"
    find .lake/packages | head -20
fi
must "nothing is left to build" run "$mathlib" lake build --no-build
must "zan build again" run "$mathlib" zan build

step "a proof that is wrong"
echo 'example : (2 : Nat) = 3 := by norm_num' >> Work.lean
if run "$mathlib" lake build; then
    fault "the build of a wrong proof must fail"
fi

step "zan pool"
printf '%s\n' '{"cmd": "import Mathlib\nexample : Nat.factorial 3 = 6 := by decide", "id": "good"}' \
    '{"cmd": "import Mathlib\nexample : Nat.factorial 3 = 7 := by decide", "id": "bad"}' > requests
docker run --rm -i --read-only --network none --user "$(id -u):$(id -g)" --tmpfs /tmp \
    -v "$PWD:/work" "$mathlib" zan pool --workers 1 --import Mathlib < requests | tee answers \
    || fault "zan pool"
must "the answers of zan pool" jq -se 'map({(.id): ([.messages[]?.severity] | index("error") != null)}) | add
    == {"good": false, "bad": true}' answers

step "zan doctor"
must "zan doctor" run "$mathlib" zan doctor | tee doctor.log
if grep "not cloned" doctor.log; then
    fault "zan doctor must know the shared packages"
fi

step "a project with another commit of a package does not use the images' packages"
mkdir "$work/other"
cd "$work/other"
cp "$work/math/lakefile.toml" "$work/math/lean-toolchain" .
jq '(.packages[] | select(.name == "batteries")).rev = "0000000000000000000000000000000000000000"' \
    "$work/math/lake-manifest.json" > lake-manifest.json
if run "$mathlib" zan sync --frozen > sync.log 2>&1; then
    fault "zan sync must fail, it has no network"
fi
cat sync.log
must "zan sync names the package" grep -q "the project has another commit of batteries" sync.log
cd "$work/math"

step "sizes"
size="$(du -sk .lake | cut -f1)"
echo "one more project: $size KiB"
must "one more project needs less than 50 MiB" test "$size" -lt 51200
docker image ls --format '{{.Repository}}:{{.Tag}} {{.Size}}'
docker history --format '{{.Size}} {{.CreatedBy}}' "$mathlib" | head -8

echo
echo "$faults faults"
test "$faults" = 0
