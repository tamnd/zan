# Security policy

## Supported versions

zan is in early development. We fix security problems only in the latest release.

## Report a problem

Do not open a public issue for a security problem. Use GitHub private vulnerability reporting:

1. Go to the [Security tab](https://github.com/tamnd/zan/security) of this repository.
2. Click "Report a vulnerability".
3. Describe the problem, the affected versions and the steps to reproduce it.

We reply within 7 days. We tell you when the fix is ready and we credit you in the release notes, unless you ask us not to.

## Scope

These areas are important for security in zan:

- The verification of downloaded toolchains and artifacts.
- The extraction of archives. zan must reject absolute paths, `..` entries and symbolic links that point outside the target directory.
- The store and its file permissions.
- The installer scripts.
