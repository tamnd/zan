# Changelog

All notable changes to zan are in this file. The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/). zan uses [Semantic Versioning](https://semver.org/). Before 1.0, a minor release can contain breaking changes. We list each breaking change under "Breaking".

## Unreleased

### Fixed

- The checksum file of the Windows archive named the file `*dist/zan-x86_64-pc-windows-msvc.zip`, so `sha256sum -c` could not find the archive. The checksum files now contain only the archive name.

### Added

- `zan-store`: the content-addressed store. Objects are in `objects-v1` and their names are BLAKE3 digests, with a `.x` suffix for executable files. Trees use the canonical text form and are in `trees-v1`. `adopt` changes an extracted directory into store objects with hard links, so the data is not copied a second time. `publish` moves a staging directory into place with one rename. `checkout` makes a project tree with the link mode from the `zan-fs` probe. The store refuses a layout version that is newer than the version it knows.
- `zan-catalogue`: the release catalogue that is in the binary. It lists each `lean4` release and the `lean4-nightly` releases of the last 120 days, with the size and SHA-256 of each archive. The URL of an archive comes from a template for each origin. The catalogue is in a small binary format, and `data/catalogue.txt` is a text copy for review. GitHub has no SHA-256 for releases before v4.20.0, so these archives have no SHA-256 in the catalogue yet.
- `zan-imports`: Lean names, and a port of the import header parser of Lean (`ParseImportsFast`). It gives the same imports and the same errors as `lean --deps-json`. We compared the two on the 2,591 source files of Lean 4.36.0 and on 23,000 random headers.
- `zan-manifest`: reads `lake-manifest.json` as Lake 1.3.0 reads it. It reads the same schema versions as Lake: the old whole-number versions from 5, and the versions 1.x.y. It ports the JSON parser of Lean, so a file that Lake refuses gives the same message in zan. We compared the two on 90 fixtures and 14,000 changed manifests. The only difference: Lake breaks a value longer than 80 columns over more lines in an error message, and zan keeps it on one line.
- `zan-olean`: reads the header of an `.olean` file, the imports of the module and whether the module starts with `module`. It reads olean versions 2, 4 and 5 (Lean 4.36 to 4.38), and it checks each object that it reads, so a damaged file gives an error and not a panic. The imports are the same as `lean --deps-json` gives for the sources of all core modules of Lean 4.36.0, 4.37.1 and 4.38.0-rc2.
- `zan-dev catalogue` makes the catalogue from release.lean-lang.org and the GitHub API. `--unpack` downloads an archive and records its unpacked size, entry count and tree id. `--hash-missing` downloads archives that have no SHA-256 and records the SHA-256 that it computes. This tool is not published.
- `zan toolchain install` downloads a release from the catalogue, checks the SHA-256 while it extracts, adds the files to the store and checks the tree against the catalogue. `stable`, `beta` and `nightly` resolve to the newest release in the catalogue. Two processes that install the same toolchain wait for each other. On a terminal, zan shows the download progress. With `--json`, it writes `toolchain.download.progress` and `toolchain.installed` events.
- `zan toolchain list` shows the toolchains of zan and of elan, newest first, and the newest stable, beta and nightly release. zan marks the toolchains of elan with `(elan)`.
- `zan toolchain uninstall` removes a toolchain that zan installed. It never removes a toolchain of elan, and it tells you the elan command instead.
- `zan_fetch::download_with_progress` is `download` with a callback for the bytes that arrive.
- `zan-fetch` computes the BLAKE3 of each file while it extracts the file. `Store::adopt_hashed` uses these digests, so zan does not read the files of a toolchain from disk a second time.
- On Linux, `Store::adopt` syncs the file system one time with `syncfs` before it links the new objects, and does not sync each file. A toolchain has about 19,000 files, and their `fsync` calls took more than four minutes on a slow disk. `zan_fs::sync_filesystem` is the new helper.
- `zan toolchain show` tells you the active toolchain and the reason. The order is the same as in elan: the `+toolchain` argument, `ZAN_TOOLCHAIN`, `ELAN_TOOLCHAIN`, then for each directory from the current directory up: an override, `lean-toolchain`, `leanpkg.toml` and the toolchain directory, and last the default. The overrides and the default of zan come before the overrides and the default of elan. With `-v`, zan shows each check. With `--json`, it writes a `toolchain.active` event.
- `zan toolchain which <tool>` writes the path of a program in the active toolchain. It installs the toolchain first if it is not installed.
- `zan toolchain pin <toolchain>` writes `lean-toolchain` in the project root, and keeps the line ending of the file. A channel is written as its release, unless you give `--channel`. `pin --override` sets an override for a directory in `overrides.toml` in the config directory, and `pin --override --unset` removes it.
- `zan toolchain default <toolchain>` sets the default toolchain in `zan.toml` in the config directory. `default none` removes it. zan keeps the comments and the other keys of the file.
- `ZAN_CONFIG_DIR` sets the config directory. The default is `~/.config/zan`, or `$XDG_CONFIG_HOME/zan`, or `%APPDATA%\zan\config` on Windows.
- The proxies `lean`, `leanc`, `leanchecker`, `leanmake`, `lean-beam` and any other name run the program with the same name from the active toolchain. A link to zan with the name of the program is the proxy. A `+toolchain` first argument selects the toolchain. The proxy installs a release that is not installed. On Unix, zan replaces itself with the program, so the exit status and signals pass through. The program gets `ELAN_TOOLCHAIN`, `ZAN_TOOLCHAIN`, `ELAN_HOME` and `LEAN_RECURSION_COUNT` as with elan, and the directory of the proxies comes first on `PATH`. If the toolchain does not have the program, the proxy runs the first program with that name on `PATH`, but not itself. After 5 proxy calls inside each other, the proxy stops with `Z0501`. A toolchain from an override prints the two notes of elan, unless `ELAN_NO_OVERRIDE_NOTICE` or `ZAN_NO_OVERRIDE_NOTICE` is set.
- The `lake` proxy runs the Lake of the active toolchain. Lake keeps its cache in `lake-v1` in the cache of zan (`LAKE_CACHE_DIR`), unless you set `LAKE_CACHE_DIR`. An empty value stays empty and turns the cache off. `ELAN` is empty for Lake. So when `lake update` changes `lean-toolchain`, Lake stops with exit code 4, and zan installs the new toolchain and runs the same Lake command again one time. The `lake` proxy waits for Lake and does not replace itself. A signal that stops Lake also stops zan.
- `lean --server` gets `LAKE` set to the `lake` proxy next to the `lean` proxy, unless `LAKE` is set. So the language server uses the cache of zan too.
- On Unix, the `lake` proxy answers `lake --version`, `lake env` and `lake env <program>` without Lake when it can. The first time, zan runs Lake and records the answer: `lake --version` in the cache of zan, and `lake env` in `.lake/zan/env-v1.json`. Later calls give the recorded answer while the inputs stay the same. The inputs are the toolchain, the directory, the configuration files of the workspace and its packages, the manifest, `lean-toolchain`, the configuration of Lake, and the variables that start with `LAKE`, `LEAN`, `ELAN`, `RESERVOIR` or `ZAN`, and `HOME`, `XDG_CACHE_HOME`, `XDG_CONFIG_HOME`, `AR` and `CC`. Lake puts its directories before `PATH`, `LEAN_PATH`, `LEAN_SRC_PATH` and the search path for shared libraries, so a different value of these variables does not run Lake again. On a warm project, `lake env` takes about 15 ms instead of about 0.3 s.
- On Unix, the `lake` proxy records the answers of `lake setup-file`, which the language server runs each time it opens a file. When Lake answers with exit code 0, zan records the answer in `.lake/zan/setup-file-v1`. A later call with the same arguments, header and variables gives the recorded answer without Lake, while these files stay the same: the inputs of `lake env`, and for each imported module its artifacts, its `.trace` and `.ilean` files and its source. zan compares the size, the times and the inode of each file. zan does not record a failure, an answer that loads shared libraries, or an answer that depends on a source or configuration file that changed in the 2 seconds before Lake finished.

## 0.0.2 - 2026-12-21

This release adds the command tree and the download path for milestone v0.1.0. The `zan` binary parses all commands and options, and it shows help, error code pages and shell completions. The other commands are not available yet, and they exit with status 1.

### Added

- `zan-cli`: the command tree and the global options from the CLI reference, the dispatch on the program name (`zan`, `zanx`, `lake`, `elan` and the toolchain proxies), and the `+toolchain` argument.
- `zan help <code>` shows the summary of an error code and the link to its page. `zan help <command>` shows the help of a command.
- `zan generate-shell-completion` writes completion scripts for Bash, Elvish, Fish, PowerShell and Zsh.
- `zan-fetch`: one-pass verification and extraction of `.tar.zst` archives. It computes the SHA-256 while it reads, checks the zstd magic and rejects HTML pages, limits the zstd window to 128 MiB, and reads the tar stream with a strict reader of its own. Each entry is checked against the extraction rules before it is written.
- `zan-http`: one HTTP client for all requests, with rustls and HTTP/2. It retries transient failures with backoff and jitter, honours `Retry-After`, continues an interrupted body with `Range` and `If-Range`, detects stalls (under 1 KiB/s for 15 s), follows at most 5 redirects and only to HTTPS URLs, and fails at once with `Z0101` in offline mode. `ZAN_HTTP_TIMEOUT`, `ZAN_NATIVE_TLS` and `SSL_CERT_FILE` change its settings.
- `zan_fetch::download` reads an archive from a URL through `zan-http` and downloads it one more time if the first copy fails verification.

## 0.0.1 - 2026-12-20

This is the first release. It contains the base crates for milestone v0.1.0. The `zan` binary only prints its version in this release. Do not use it yet.

### Added

- `zan-errors`: the registry of error and warning codes (`Z0101` to `Z0903`), the `Diagnostic` type and the exit statuses.
- `zan-fs`: atomic writes (temporary file, sync, rename), advisory file locks that record the holder's process id, the link mode probe (clone, then hardlink, then copy) and `CACHEDIR.TAG`.
- `zan-hash`: a port of Lake's trace hashes (MurmurHash64A with seed 11, `mixHash`, `Hash.nil`, CRLF to LF text hashing), checked against files that Lake wrote.
- `zan-output`: formats for counts, sizes and durations, colour choice, diagnostic rendering, path display and the `--json` event envelope.
- `zan-version`: the order of Lean releases (milestone, release candidate, release, nightly) and the elan toolchain name grammar, with the directory name encoding. We test it against all `lean4` and `lean4-nightly` tags.
