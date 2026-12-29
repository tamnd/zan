# Security policy

## Supported versions

zan is in early development. We fix security problems only in the latest release.

## Report a problem

Do not open a public issue for a security problem. Use GitHub private vulnerability reporting:

1. Go to the [Security tab](https://github.com/tamnd/zan/security) of this repository.
2. Click "Report a vulnerability".
3. Describe the problem, the affected versions and the steps to reproduce it.

We reply within 7 days. We tell you when the fix is ready and we credit you in the release notes, unless you ask us not to.

We ask you to keep the problem private until the fix is out, or for 90 days after your report. If we need more time, we ask you first.

## Check a release

The checksum file of each release after 0.5.0 has a signature. `zan self update` checks it before it installs anything. To check a download yourself, get `sha256.sum`, `sha256.sum.minisig` and the archive from the [release](https://github.com/tamnd/zan/releases), and run these commands with [minisign](https://jedisct1.github.io/minisign/):

```sh
minisign -V -P RWSOXvF4G6rVE32ZHKutsyVvm/OaZEtER5KvDF0B8MPx4ka2zRsGXgFT -m sha256.sum
sha256sum --check --ignore-missing sha256.sum
```

The first command also writes the version, for example `zan 0.6.0`. The public key is in this file and in `crates/zan-self/release.pub`.

If GitHub does not answer, the newest release is also at `https://releases.zan.tamnd.com/<tag>/`, for example `https://releases.zan.tamnd.com/v0.6.0/sha256.sum`. `zan self update` uses this copy only for releases with a signature.

GitHub also keeps a record of the workflow that built each archive. Check it with `gh attestation verify <archive> --repo tamnd/zan`.

## See what is in the program

Each release after 0.5.0 has the file `zan.cdx.json`. It lists the crates that zan links, with their versions, licenses and checksums, in the [CycloneDX](https://cyclonedx.org) format. Most security scanners can read it, for example `grype sbom:zan.cdx.json`. The program has the same list in it, so a scanner of a container image finds the crates of zan too.

## Build a release yourself

After 0.5.0 you can build the Linux archives of a release from the source and get the same files, byte for byte. You need the Ubuntu version that `.github/workflows/release.yml` names for the target, and for the `musl` targets the package `musl-tools`. The archive for x86-64, for example:

```sh
git clone --branch v0.6.0 https://github.com/tamnd/zan
cd zan
rustup target add x86_64-unknown-linux-musl
python3 installer/third-party-licenses.py THIRD_PARTY_LICENSES.txt
python3 installer/build.py x86_64-unknown-linux-musl dist
```

Compare the file in `dist` with `sha256.sum` of the release. A job of this repository does this each week. The programs for macOS and Windows still differ from one build to the next.

## What zan trusts

This table shows how zan checks each kind of data that it downloads:

| Data | Check | What you still trust |
|---|---|---|
| Lean toolchains | SHA-256 in the catalogue of zan | GitHub, when the catalogue was made |
| Libraries | The Git commit in `lake-manifest.json` | The author of the library |
| Branches, tags and the answers of Reservoir | HTTPS, and limits on size, names and URLs | The server |
| Mathlib build files | HTTPS, then the hashes in each file | The Mathlib server |
| Build files of a Lake cache service | HTTPS, then the Lake hash of each file | The service |
| `leantar`, the program that unpacks the Mathlib build files | SHA-256 in zan | The releases of `tamnd/leantar` |
| A bundle of `zan pack` | The catalogue, the Git commits, and the hashes in the bundle | For Mathlib build files, the person who made the bundle |
| zan (`zan self update`) | Signature and SHA-256 | The release key of zan |

The hashes of Lake are 64 bits long and are not cryptographic. They find damage, but not an attack.

These things are not a security problem in zan:

- A `lakefile.lean` or a Lean file runs code. zan runs the code of a lakefile to read it, as Lake does, and zan has no sandbox. `lake check` has one.
- A program that runs as your user changes the store or the build files of a project.

## Scope

These areas are important for security in zan:

| Area | Rules | Code |
|---|---|---|
| Downloads | Only HTTPS, except to this computer. No credentials to a different host. A limit on the size. | `crates/zan-http` |
| Archives | No absolute paths, no `..`, no link that points outside the target directory, no two entries for one path, a limit on the size. | `crates/zan-fetch` |
| Git | Only HTTPS and SSH for a URL that a dependency gives. | `crates/zan-git` |
| Store | A file gets its name from its BLAKE3 hash and never changes. | `crates/zan-store` |
| Paths that a dependency gives | zan writes no package outside the directory for packages, and nothing into the `.git` directory of another package. | `crates/zan-resolver/src/path.rs` |
| Bundles of `zan pack` | Nothing in a bundle is trusted. | `crates/zan-pack`, `crates/zan/src/pack_import.rs` |
| Updates | No version without a signature after 0.5.0. | `crates/zan-self` |
| Installers | The SHA-256 of the archive is in the script. | `installer/` |
| Releases | A tag starts the workflow. The secrets are in an environment that only tags `v*` can use. | `.github/workflows/release.yml` |

## How we test it

- Fuzz tests run each night on the code that reads files from outside. See `fuzz/`.
- `cargo-deny` and `cargo-vet` check each dependency in CI. See `supply-chain/`.
- The compiler warns about `unsafe` code, and CI does not accept warnings. A comment at each `unsafe` block says why it is correct.

No person outside the project has reviewed the security of zan yet. We want this review before 1.0.
