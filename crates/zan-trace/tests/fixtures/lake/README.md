# Lake fixtures for module traces

Each folder `<tag>` holds what `lake build` of Lake `<tag>` read and wrote
for three small projects. `tests/module_traces.rs` computes the trace of
each module and compares it with the `.trace` file next to the source.

- `root.txt`: the folder of the projects on the runner. The captions of
  the source files hold this path.
- `lean-version.txt`, `lean-githash.txt`: the output of `lean --version`
  and `lean --githash`.
- `names.txt`: the output of `names.lean` (below): the hash of each name,
  the order of `NameMap`, and the command line form of option values.
- `dep`, `pmod`, `lfile`: the sources and the lakefiles. Each `.trace`
  file is next to its source; Lake wrote it to `.lake/build/lib/lean`.

- `link`: a project with three libraries, and in `link/build` the `.trace`
  and `.hash` files of its `.lake/build` after `lake build Link Exp Dbg`.
  Lake made the object files and the static libraries of all three.
  `tests/native_traces.rs` computes their traces.
- `exe`: a project with four executables and a package `dep`, and in
  `exe/build` and `exe/dep/build` the same files of both `.lake/build`
  after `lake build`. `exe-darwin` and `exe-windows` have only the traces
  of the executables on macOS and on Windows. `tests/native_traces.rs`
  computes their traces.

Do not change these files by hand. The `.gitattributes` file keeps the
bytes, also the CRLF line ends of `pmod/Crlf.lean`.

## Make the fixtures again

The fixtures came from the GitHub workflow below, on the temporary branch
`tmp/trace-fixtures`. To make them again or to add a tag:

1. Make a branch with the workflow in `.github/workflows/tracefix.yml`,
   `run.sh` and `names.lean` in `.tracefix/`, and the projects in
   `.tracefix/projects/`. The projects are the `dep`, `pmod` and `lfile`
   folders of a tag folder here, with no `.trace` files and with two more
   files: `lfile/stamp.txt` holds `stamp 1` and a newline, and
   `lfile/pkgstamp.txt` holds `pkg stamp` and a newline. `run.sh` writes
   `pmod/Crlf.lean` itself, so that the CRLF line ends stay.
2. Put the tags in the `run.sh` line of the workflow, without the `v`.
3. Push the branch. The workflow builds each project with each tag,
   builds `pmod` again (each module must be up to date), and uploads the
   folder `out`.
4. Download the artifact with `gh run download <run id>`. For each tag,
   copy the files of the tag folder here from `v<tag>` of the artifact:
   the `.trace` files come from `<project>/.lake/build/lib/lean/`.
5. Add the tag to `TAGS` in `tests/module_traces.rs`. Add it to the
   epochs in `src/epoch.rs` only if its traces fit an epoch.

The fixtures of v4.32.0, v4.36.0 and v4.38.0-rc2 come from run
51226134623, those of v4.37.0 from run 51229267036, and those of v4.37.1,
v4.32.1, v4.32.2, v4.33.0, v4.33.1, v4.34.0, v4.34.1 and v4.35.0 from run
51321911472. That run also built v4.37.0 again, and its traces had the
same bytes as the fixtures here.

The `link` folders of all tags come from run 51445886376, with the script
`link.sh` (below) in place of `run.sh`. It needs the Lean files and the
lakefile of a `link` folder here in `.tracefix/projects/link`. The folder
`build` here is `.lake/build` of the artifact. That run built each project
two times, and the second build made nothing.

The `exe` folders of all tags come from run 51467793834, with the script
`exe.sh` (below) in place of `run.sh`, on `ubuntu-latest` with the first
argument `linux` after the work folder. The same run made `exe-darwin` for
v4.32.2, v4.33.1, v4.34.0 and v4.37.1 on `macos-latest`
(`darwin_aarch64`), and `exe-windows` for v4.32.2, v4.34.0 and v4.37.1 on
`windows-latest` (`windows`), from the `.lake/build/bin` of the artifact.
Here too, the second build made nothing.

### `.github/workflows/tracefix.yml`

```yaml
name: tracefix
on:
  push:
    branches: [tmp/trace-fixtures]
permissions:
  contents: read
jobs:
  build:
    runs-on: ubuntu-latest
    timeout-minutes: 60
    steps:
      - uses: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1 # v7.0.1
        with:
          persist-credentials: false
      - name: Build the projects
        run: .tracefix/run.sh "$RUNNER_TEMP/tf" 4.32.0 4.36.0 4.37.0 4.38.0-rc2
      - uses: actions/upload-artifact@cf430e030ddbb5b0abf93d22962f4752f3646cd9 # v7.0.2
        if: always()
        with:
          name: tracefix
          path: ${{ runner.temp }}/tf/out
          if-no-files-found: error
          include-hidden-files: true
          retention-days: 14
```

### `.tracefix/run.sh`

```sh
#!/bin/sh
# run.sh WORK VERSION...: build the hand-made projects with Lake VERSION and
# put the sources, the lakefiles, the traces, the hashes and the logs in
# WORK/out/vVERSION. Temporary: fixtures for zan-trace (issue #3).
set -eu
work=$1
shift
here=$(cd "$(dirname "$0")" && pwd)
mkdir -p "$work/out"
for v in "$@"; do
  d="lean-$v-linux"
  tc="$work/tc/$d"
  if [ ! -d "$tc" ]; then
    mkdir -p "$work/tc"
    curl -fsSL --retry 5 -o "$work/tc/$d.tar.zst" \
      "https://github.com/leanprover/lean4/releases/download/v$v/$d.tar.zst"
    tar --zstd -xf "$work/tc/$d.tar.zst" -C "$work/tc"
    rm "$work/tc/$d.tar.zst"
  fi
  out="$work/out/v$v"
  src="$work/src/v$v"
  mkdir -p "$out" "$src"
  "$tc/bin/lean" --version > "$out/lean-version.txt"
  "$tc/bin/lean" --githash > "$out/lean-githash.txt"
  "$tc/bin/lean" --print-prefix > "$out/lean-prefix.txt" 2>&1 || true
  (cd "$here" && "$tc/bin/lean" --run names.lean) > "$out/names.txt" 2>&1 || echo "names failed" >> "$out/names.txt"
  cp -R "$here/projects/." "$src/"
  printf 'module\r\n\r\npublic import Pmod.A\r\n\r\npublic def crlf : Nat := a + 2\r\n' > "$src/pmod/Crlf.lean"
  for p in dep pmod lfile; do
    case $p in
      pmod) targets="Pmod Pmod.D Pmod.E Plain Plat Pre UsePre Crlf" ;;
      lfile) targets="Lf Lg" ;;
      *) targets="Dep" ;;
    esac
    # shellcheck disable=SC2086
    (cd "$src/$p" && PATH="$tc/bin:$PATH" lake build -v $targets) > "$out/$p-build.log" 2>&1 \
      || echo "build failed: $?" >> "$out/$p-build.log"
  done
  # Build again: every module must be up to date.
  (cd "$src/pmod" && PATH="$tc/bin:$PATH" lake build -v Pmod Pmod.D Pmod.E Plain Plat Pre UsePre Crlf) \
    > "$out/pmod-rebuild.log" 2>&1 || true
  (cd "$src" && find . -path '*/.lake/packages' -prune -o \( -name '*.lean' -o -name 'lakefile.*' \
    -o -name '*.txt' -o -name '*.trace' -o -name '*.hash' -o -name 'lake-manifest.json' \
    -o -name '*.setup.json' \) -print | tar -cf - -T -) | tar -xf - -C "$out"
  echo "v$v: $(find "$out" -name '*.trace' | wc -l) trace files"
  echo "src=$src" > "$out/root.txt"
done
```

### `.tracefix/names.lean`

```lean
import Lean.Util.LeanOptions
open Lean

/-- Names with string, number, long and Unicode parts. -/
def names : List Name := [
  `autoImplicit, `relaxedAutoImplicit, `pp.unicode.fun, `pp.proofs, `pp.proofs.withType,
  `pp.mvars, `pp.fieldNotation.generalized, `pp.deepTerms.threshold, `pp.oneline.omission,
  `linter.unusedVariables, `linter.missingDocs, `maxSynthPendingDepth,
  `synthInstance.maxHeartbeats, `trace.Meta.synthInstance, `diagnostics.threshold,
  `maxHeartbeats, `maxRecDepth, `pp.all,
  `a, `b, `a.b, `b.a, `x.y.z.w.v.u.t.s.r.q.p,
  `averyveryverylongoptionnamepartthatgoesonandon.withanother.longpart.and.more.parts,
  `abcdefgh, `abcdefghi, `abcdefghijklmnop, `abcdefghijklmnopq,
  `Été.α₁, `«my-mod», `«a.b», .str .anonymous "",
  .num .anonymous 0, .num .anonymous 7, .num `a 1, .num `a 2, .num (.num `a 1) 0,
  .num `a 18446744073709551615, .num `a 18446744073709551616,
  .num `a 100000000000000000000000, .str (.num `x 3) "y", .num `x.y 3,
  .num `x.y 30, .num (.num (.num `z 1) 2) 3
]

def main : IO Unit := do
  for n in names do
    IO.println s!"hash {n.hash} {n}"
  let opts : LeanOptions := ⟨names.foldl (fun m n => m.insert n (LeanOptionValue.ofBool true)) {}⟩
  let line := opts.values.foldl (init := "") fun s n v => s ++ s!"order -D{n}={v.asCliFlagValue}\n"
  IO.print line
  let vals : LeanOptions := ⟨({} : NameMap LeanOptionValue)
    |>.insert `s (.ofString "⋯ \"x\"") |>.insert `n (.ofNat 12345678901234567890123)
    |>.insert `t (.ofBool false) |>.insert `s (.ofString "second")⟩
  let line := vals.values.foldl (init := "") fun s n v => s ++ s!"value -D{n}={v.asCliFlagValue}\n"
  IO.print line
```

### `.tracefix/link.sh`

```sh
#!/bin/sh
# link.sh WORK VERSION...: build the project `link` with Lake VERSION and put
# the traces, the hashes and the logs in WORK/out/vVERSION/link.
set -eu
work=$1
shift
here=$(cd "$(dirname "$0")" && pwd)
mkdir -p "$work/out"
for v in "$@"; do
  d="lean-$v-linux"
  tc="$work/tc/$d"
  mkdir -p "$work/tc"
  curl -fsSL --retry 5 -o "$work/tc/$d.tar.zst" \
    "https://github.com/leanprover/lean4/releases/download/v$v/$d.tar.zst"
  tar --zstd -xf "$work/tc/$d.tar.zst" -C "$work/tc"
  rm "$work/tc/$d.tar.zst"
  out="$work/out/v$v/link"
  src="$work/src/v$v/link"
  mkdir -p "$out" "$work/src/v$v"
  cp -R "$here/projects/link" "$src"
  build() {
    (cd "$src" && PATH="$tc/bin:$PATH" lake build -v Link Exp Dbg)
  }
  build > "$out/build.log" 2>&1 || echo "build failed: $?" >> "$out/build.log"
  # Build again: each object file and each library must be up to date.
  build > "$out/rebuild.log" 2>&1 || echo "build failed: $?" >> "$out/rebuild.log"
  (cd "$src" && find . \( -name '*.lean' -o -name 'lakefile.*' -o -name '*.trace' \
    -o -name '*.hash' -o -name 'lake-manifest.json' \) -print | tar -cf - -T -) | tar -xf - -C "$out"
  (cd "$src" && find .lake/build -type f | LC_ALL=C sort) > "$out/files.txt"
  echo "v$v: $(find "$out" -name '*.o*.trace' | wc -l) object traces, $(find "$out" -name '*.a*.trace' | wc -l) library traces, $(grep -c failed "$out/build.log" || true) failed"
  rm -rf "$tc"
done
```

### `.tracefix/exe.sh`

```sh
#!/bin/sh
# exe.sh WORK OS VERSION...: build the executables of the project `exe` with
# Lake VERSION for OS (linux, darwin_aarch64, windows) and put the traces, the
# hashes and the logs in WORK/out/vVERSION/exe.
set -eu
work=$1 os=$2
shift 2
here=$(cd "$(dirname "$0")" && pwd)
mkdir -p "$work/out" "$work/tc"
for v in "$@"; do
  d="lean-$v-$os"
  tc="$work/tc/$d"
  curl -fsSL --retry 5 -o "$work/tc/$d.tar.zst" \
    "https://github.com/leanprover/lean4/releases/download/v$v/$d.tar.zst"
  (cd "$work/tc" && zstd -dc "$d.tar.zst" | tar -xf -)
  rm "$work/tc/$d.tar.zst"
  out="$work/out/v$v/exe"
  src="$work/src/v$v/exe"
  mkdir -p "$out" "$work/src/v$v"
  cp -R "$here/projects/exe" "$src"
  build() {
    (cd "$src" && PATH="$tc/bin:$PATH" lake build -v)
  }
  build > "$out/build.log" 2>&1 || echo "build failed: $?" >> "$out/build.log"
  # Build again: each object file and each executable must be up to date.
  build > "$out/rebuild.log" 2>&1 || echo "build failed: $?" >> "$out/rebuild.log"
  (cd "$src" && find . -type f \( -name '*.lean' -o -name 'lakefile.*' -o -name '*.trace' \
    -o -name '*.hash' -o -name 'lake-manifest.json' \) -print > "$work/list" \
    && tar -cf - -T "$work/list") | tar -xf - -C "$out"
  (cd "$src" && find .lake/build dep/.lake/build -type f | LC_ALL=C sort) > "$out/files.txt"
  echo "v$v: $(find "$out" -path '*/bin/*.trace' | wc -l) executables, $(grep -c failed "$out/build.log" || true) failed"
  for f in "$out"/.lake/build/bin/*.trace; do echo "== $f"; cat "$f"; echo; done
  tail -5 "$out/rebuild.log"
  rm -rf "$tc"
done
```
