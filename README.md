# zan

zan installs Lean 4, picks the right version for each project, and gets Mathlib ready to use.

[![CI](https://github.com/tamnd/zan/actions/workflows/ci.yml/badge.svg)](https://github.com/tamnd/zan/actions/workflows/ci.yml)
[![crates.io](https://img.shields.io/crates/v/zan)](https://crates.io/crates/zan)
[![License](https://img.shields.io/badge/license-Apache--2.0-blue)](#license)

It does the work of [elan](https://github.com/leanprover/elan), and it runs Lake for you with your existing projects. Before 1.0, a new release can still change a command, and the [changelog](CHANGELOG.md) then says so. If something does not work, please [tell us](https://github.com/tamnd/zan/issues).

## Install

On Linux and macOS:

```sh
curl -LsSf https://zan.tamnd.com/install.sh | sh
```

On Windows, in PowerShell:

```powershell
powershell -ExecutionPolicy ByPass -c "irm https://zan.tamnd.com/install.ps1 | iex"
```

Or use a package manager:

```sh
brew install tamnd/tap/zan               # macOS and Linux
scoop bucket add tamnd https://github.com/tamnd/scoop-bucket
scoop install tamnd/zan                  # Windows
cargo install zan --locked               # any system with Rust
zan self install                         # after cargo: adds lean and lake
docker run --rm -it ghcr.io/tamnd/zan    # a container with zan ready
```

`zan self install` adds the `lean` and `lake` commands. The other ways do it for you.

To remove zan, run `zan self uninstall --purge`. It also removes the toolchains, the cache and the settings. If a package manager installed zan, zan keeps the binary and gives the command that removes it, for example `cargo uninstall zan`.

## Start a project

```console
$ zan new hello
$ cd hello
$ lake build
$ lake exe hello
Hello, world!
```

You do not need to install Lean first. zan downloads the version that the project names in its `lean-toolchain` file.

For a project with Mathlib, already built:

```sh
zan new --mathlib my-project
```

## Use it with what you have

- Your projects stay ordinary Lean projects. Someone without zan can open and build them.
- `lean`, `lake` and VS Code work as before.
- You can keep elan. zan finds the versions that elan installed and never deletes them. VS Code then keeps using elan. To use zan there, run `zan self install --as-elan`, and `zan elan restore` undoes it.
- When something is wrong, `zan doctor` tells you what to fix.

Read the [documentation](https://zan.tamnd.com/docs/) for the rest, and the [roadmap](https://zan.tamnd.com/roadmap) for what comes next.

## Long paths on Windows

On Windows, keep your projects in a short directory. Lean and Lake fail on a path over 260 characters, and the Windows setting `LongPathsEnabled` does not change that. `zan doctor` gives a warning if the directory of your project is too long. This is the result of a test with Lean v4.37.1, with the setting on and off:

| Program | A path over 260 characters |
| --- | --- |
| `lean` | fails |
| `lake` | fails |
| clang, which compiles the C files of Lean | works |
| git, when zan runs it | works |
| git, when Lake runs it | works only after `git config --global core.longpaths true` |

## Contributing

Read [CONTRIBUTING.md](https://github.com/tamnd/zan/blob/main/CONTRIBUTING.md) before you open a pull request.

## License

zan is licensed under the [Apache License, Version 2.0](https://github.com/tamnd/zan/blob/main/LICENSE).

Unless you state otherwise, any contribution that you submit for inclusion in zan has the same license, without additional terms or conditions.
