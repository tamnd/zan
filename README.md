# zan

An extremely fast Lean toolchain and package manager, written in Rust.

[![CI](https://github.com/tamnd/zan/actions/workflows/ci.yml/badge.svg)](https://github.com/tamnd/zan/actions/workflows/ci.yml)
[![License](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue)](#license)

zan is a fast replacement for the tools around Lean 4. It manages toolchains like elan, fetches build caches like `lake exe cache get`, and works with your existing Lake projects. It does not replace Lean or Lake. It removes the work that Lean users wait for every day.

> [!WARNING]
> zan is in early development. It is not ready for daily use. The commands below show the plan for the first release.

## Why zan

The Lean ecosystem has good tools, but they are slow and heavy outside of Lean itself.

- A command such as `lake env` loads the full workspace first. On a Mathlib project this costs about 7 s of CPU time and about 820 MB of memory.
- Each toolchain uses about 3.5 GB of disk. A new toolchain comes out every month.
- Each Mathlib project keeps its own copy of the Mathlib build, which is 7 GB or more.
- A cache miss can start a Mathlib build from source without a warning.

zan fixes these problems with one content-addressed store per machine, native fast paths for common commands, and a guard that stops accidental builds.

## Goals

| Operation | Today | zan target |
|---|---|---|
| `lake env` and `lake setup-file` on a Mathlib project | seconds, about 820 MB | under 5 ms, under 15 MB |
| `cache get` when all files are present | 2.4 s to 9.5 s | under 20 ms |
| No-op build of a Mathlib-sized project | 1.58 s | under 15 ms |
| New project on a Mathlib revision that is already on the machine | minutes and 7 GB of disk | under 1 s and under 50 MB |
| Elaboration of a Lean file | set by `lean` | the same, because zan does not change Lean |

We measure each number and publish the method. We do not claim speedups for work that Lean itself does.

## Planned usage

Install zan. Keep your project files. The `lean` and `lake` commands then run through zan.

```console
$ zan toolchain install stable
$ cd my-project
$ lake exe cache get
$ lake build
```

Create a new project that uses Mathlib:

```console
$ zan new fermat --mathlib
$ cd fermat
$ zan build
```

## Compatibility

zan reads and writes the same files as Lake: `lean-toolchain`, `lakefile.toml`, `lakefile.lean` and `lake-manifest.json`. A project that you use with zan also builds with elan and Lake. zan works with VS Code and the other Lean editors without a change to their settings.

## Roadmap

The work is split into milestones. Each milestone has a tracking issue with a checklist.

| Release | Theme |
|---|---|
| 0.1 | Drop-in: toolchains, `lean` and `lake` proxies, `cache get`, the store |
| 0.2 | Projects: `zan new`, `add`, `remove`, `update`, `upgrade`, `sync` |
| 0.3 | Plan: native traces, `zan plan`, `why-rebuild`, the accidental build guard |
| 0.4 | Build: a native build engine (opt-in), `run`, `test`, `tool run` |
| 0.5 | Fleets: `zan pool` for AI workloads, container images, offline bundles |
| 1.0 | Stable |

See the [milestones](https://github.com/tamnd/zan/milestones) for the current status.

## Contributing

Read [CONTRIBUTING.md](CONTRIBUTING.md) before you open a pull request. The output and writing rules are in [STYLE.md](STYLE.md).

## License

zan is licensed under either of these licenses, at your option:

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE))
- MIT license ([LICENSE-MIT](LICENSE-MIT))

Unless you state otherwise, any contribution that you submit for inclusion in zan is dual licensed as above, without additional terms or conditions.
