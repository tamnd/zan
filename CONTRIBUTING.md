# Contributing to zan

Thank you for your help. This file tells you how to build zan, how to test it, and how to send a change.

## Before you start

- For a large change, open an issue first. Describe the problem and the change that you want to make.
- Each pull request must do one thing. Keep it small.
- Link the pull request to its issue and to the milestone tracking issue, if there is one.

## Build and test

You need the Rust toolchain in `rust-toolchain.toml`. rustup installs it for you.

```console
$ cargo build
$ cargo test --workspace
```

We use cargo-nextest in CI. You can use it locally too:

```console
$ cargo nextest run --workspace
```

Before you push, run these checks:

```console
$ cargo fmt --all
$ cargo clippy --workspace --all-targets -- -D warnings
```

On Windows, a rename or a delete fails while another process has the file open. So clippy refuses `std::fs::rename`, `std::fs::remove_file` and `std::fs::remove_dir_all` outside of tests. Use the functions with the same names in `zan_fs`. To remove a temporary file, use `zan_fs::clean_file`. A new crate needs the line `#![cfg_attr(not(test), warn(clippy::disallowed_methods))]` in its `lib.rs`.

Some tests need a Lean toolchain or network access. These tests are ignored by default. Run them with `cargo test -- --ignored` on a machine that has Lean installed.

## Snapshot tests

We use insta for snapshot tests of command output. When the output changes on purpose, review the new snapshots with `cargo insta review` and commit them with your change.

## Fuzz tests

zan reads many files that it did not write: lakefiles, manifests, archives, answers of servers. A wrong file must give an error, and never a crash. The tests in `fuzz/targets` try this with millions of damaged files each night. To run one of them, for example `manifest`, install [cargo-fuzz](https://rust-fuzz.github.io/book/cargo-fuzz.html) and a nightly Rust toolchain:

```console
$ cd fuzz
$ cargo +nightly run --release --example seeds
$ cargo +nightly fuzz run manifest
```

The first command copies real files from the other tests, as a start. The tests `store`, `paths`, `hash` and `version` look for wrong results too: each one compares the code of zan with a simple model of it.

When you add code that reads a new kind of file, add a target too. When a target finds a fault, fix it and add the input to the unit tests of the crate.

## Dependencies

Each crate that zan uses needs an audit. We use [cargo-vet](https://mozilla.github.io/cargo-vet/) for this, and CI runs `cargo vet --locked`. When you add or update a crate:

1. Run `cargo vet`. If it succeeds, commit the changes in `supply-chain/`. Mozilla, Google, the Bytecode Alliance, Zcash, ISRG and Embark Studios publish their audits, and we accept them.
2. If it fails, run the `cargo vet diff` or `cargo vet inspect` command that it prints. Read the code, then record your audit with `cargo vet certify`.
3. If you cannot read all of the code, run `cargo vet add-exemption <crate> <version> --criteria safe-to-deploy --notes "<reason>"`. Tell in the pull request why zan needs the crate.

CI also runs `cargo shear --locked`, which fails if a `Cargo.toml` lists a crate that the code does not use. Remove such a crate.

We trust a publisher for a crate only if two or more of these groups trust the same publisher. Do not use `cargo vet trust --all`.

The crates without an audit are in `supply-chain/config.toml`. Most of them were already there when we started to use cargo-vet, so an exemption does not mean that somebody read the code.

## Commit messages

- Write the subject line in the imperative mood, for example "Add the toolchain name parser".
- Keep the subject line under 72 characters.
- In the body, tell why you made the change.

## Pull requests

- Use the pull request template.
- Add one `type:` label and one or more `area:` labels.
- CI must pass before a merge. We squash commits when we merge.

## Bugs

Two labels mark the bugs that cannot wait:

| Label | Meaning | What we do |
|---|---|---|
| `P0` | zan loses or damages files, gives a wrong result with no error, or has a security problem | Correct it first, and make a patch release |
| `P1` | A usual command fails or hangs on a supported system, and there is no simple way around it | Correct it in less than 7 days |

- All other bugs have no such label.
- Open an issue for each `P0` and `P1`, also when you find the bug yourself and have the correction. The issue shows how long the bug was open.
- Close the issue when the correction is on `main`.
- Do not open an issue for a security problem that is not public. [SECURITY.md](SECURITY.md) tells you how to report it.

## Releases

1. Change the version in `Cargo.toml` and add a `## <version>` section to `CHANGELOG.md`. Run `cargo run -p zan-dev -- promise --out crates/zan-dev/promise.txt`. A line that goes away in this file is a breaking change, so the changelog must have it.
2. Start the checks with `python3 .github/release/checks.py start <branch> <file>`, and look at them with `state <file>`. All must pass. An open issue with the label `release-blocker` or `P0` stops the release, and `state` shows it. For 1.0, add `--all`: it starts the checks for every exit criterion of the first five milestones, and an open `P1` stops the release too.
3. Push the tag `v<version>`. The release workflow builds the archives, signs the checksum file, makes the GitHub release, and publishes the crates and the container image.
4. Run `installer/packages.sh <version> <sha256.sum> <directory>` with the checksum file of the release. Commit `zan.rb` to `Formula/` in `tamnd/homebrew-tap` and `zan.json` to `bucket/` in `tamnd/scoop-bucket`.
5. Wait until `https://releases.zan.tamnd.com/latest` gives the new version. This takes at most 30 minutes. Then start `release-check.yml` with `version` and `from`, `images.yml` with `zan`, `count=3` and `push=true`, `nix.yml` with `release`, and `rebuild.yml` with `version`. They install the release from each channel, make the images with Lean, and build the archives again.
6. Release the docs in `tamnd/zan-site`: set `VERSION` in `tools/build.py`. Then start `examples.yml` there. It runs the commands of the docs with the new version.

## Writing rules

All text in this repository uses simple technical English. Read [STYLE.md](STYLE.md). In short: use short sentences, use the active voice, and use one word for one meaning.

## License

By contributing, you agree that your contributions are licensed under the [Apache License, Version 2.0](LICENSE).
