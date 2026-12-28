# zan with Lean and Mathlib, built: ghcr.io/tamnd/zan:mathlib-<version>.
#
#   docker build -f images/mathlib.Dockerfile \
#     --build-arg BASE=ghcr.io/tamnd/zan:lean-v4.37.1 \
#     --build-arg MATHLIB=v4.37.1 images
#
# Mathlib is in the project /opt/mathlib. A project that has the same version
# of Lean and the same commit of each package uses it from there and makes no
# clones. The files lakefile.toml, lean-toolchain and lake-manifest.json of
# /opt/mathlib are the start of such a project.
ARG BASE
FROM ${BASE}

ARG MATHLIB

COPY lakefile.toml /opt/mathlib/lakefile.toml

# Lake writes a `.hash` file next to a file that has none. It cannot do that
# in a container that only reads, so it runs here once. It builds nothing.
#
# The downloads go away in the same step, because a later one cannot make the
# image smaller.
RUN cd /opt/mathlib \
    && sed -i "s/@MATHLIB@/${MATHLIB}/" lakefile.toml \
    && echo "leanprover/lean4:${MATHLIB}" > lean-toolchain \
    && zan update \
    && zan sync \
    && zan sync --check \
    && lake build --no-build Mathlib \
    && zan cache size \
    && rm -rf /zan/git-v1 /zan/mathlib-v1 /zan/mathlib-trees-v1 /zan/mathlib-clone-trees-v1 /zan/tmp/* \
    && du -sh /opt/mathlib /opt/mathlib/.lake/packages/* /opt/mathlib/.lake/packages/mathlib/.git /zan/*

# `zan pool` checks proofs with the REPL of leanprover-community. zan builds it
# here, because a container with no network cannot get it.
RUN cd /opt/mathlib \
    && echo '{"cmd": "example : 1 + 1 = 2 := rfl"}' | zan pool --workers 1 \
    && rm -rf /zan/git-v1 /zan/tmp/*

ENV ZAN_SHARED_PACKAGES=/opt/mathlib
