#!/usr/bin/env bash
# Make a project and its bundle for three systems.
#
# Usage: make.sh PROJECT OUT
#
# PROJECT is `small` (one Git package, Batteries) or `mathlib`. OUT is a new
# directory. It gets the bundle, the project without `.lake`, the bundle id,
# PROJECT and the `pack` event. `zan` must be in PATH.
set -euo pipefail

project=$1
out=$2
mkdir -p "${out}"
out=$(cd "${out}" && pwd)
work=$(mktemp -d)
cd "${work}"
echo "${project}" > "${out}/kind"

case "${project}" in
small)
  mkdir -p demo/Demo
  cd demo
  echo 'leanprover/lean4:v4.37.0' > lean-toolchain
  cat > lakefile.toml <<'EOF'
name = "demo"
defaultTargets = ["Demo"]

[[require]]
name = "batteries"
git = "https://github.com/leanprover-community/batteries"
rev = "v4.37.0"

[[lean_lib]]
name = "Demo"
EOF
  printf 'import Batteries.Data.List.Basic\n\nexample : (2 : Nat) + 2 = 4 := rfl\n' > Demo/Main.lean
  echo 'import Demo.Main' > Demo.lean
  zan update
  zan sync
  ;;
mathlib)
  zan new demo --mathlib=v4.37.1
  cd demo
  printf 'import Mathlib.Basic.Real.Basic\n\nexample (a b : ℝ) : a + b = b + a := add_comm a b\n' > Demo/Main.lean
  printf 'import Demo.Main\n' >> Demo.lean
  ;;
*)
  echo "unknown project ${project}" >&2
  exit 2
  ;;
esac

# With `--json` the error is on stdout too: print it, or the log has no reason.
time zan --json pack "${out}/course.zanpack" \
  --platform linux-x86_64,macos-aarch64,windows-x86_64 > "${out}/pack.json" || {
  status=$?
  grep '"type":"error"' "${out}/pack.json" >&2 || tail -n 5 "${out}/pack.json" >&2
  exit "${status}"
}
jq -c 'select(.type == "pack")' "${out}/pack.json"
jq -er 'select(.type == "pack").id' "${out}/pack.json" > "${out}/id"
ls -l "${out}/course.zanpack"
cd ..
tar -cf "${out}/project.tar" --exclude=.lake --exclude=.git demo
