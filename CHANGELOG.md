# Changelog

All notable changes to zan are in this file. The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/). zan uses [Semantic Versioning](https://semver.org/). Before 1.0, a minor release can contain breaking changes. We list each breaking change under "Breaking".

## Unreleased

## 0.0.1 - 2026-12-20

This is the first release. It contains the base crates for milestone v0.1.0. The `zan` binary only prints its version in this release. Do not use it yet.

### Added

- `zan-errors`: the registry of error and warning codes (`Z0101` to `Z0903`), the `Diagnostic` type and the exit statuses.
- `zan-fs`: atomic writes (temporary file, sync, rename), advisory file locks that record the holder's process id, the link mode probe (clone, then hardlink, then copy) and `CACHEDIR.TAG`.
- `zan-hash`: a port of Lake's trace hashes (MurmurHash64A with seed 11, `mixHash`, `Hash.nil`, CRLF to LF text hashing), checked against files that Lake wrote.
- `zan-output`: formats for counts, sizes and durations, colour choice, diagnostic rendering, path display and the `--json` event envelope.
- `zan-version`: the order of Lean releases (milestone, release candidate, release, nightly) and the elan toolchain name grammar, with the directory name encoding. We test it against all `lean4` and `lean4-nightly` tags.
