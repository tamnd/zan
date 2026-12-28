# zan with one version of Lean: ghcr.io/tamnd/zan:lean-<version>.
#
#   docker build -f images/lean.Dockerfile --build-arg LEAN=v4.37.1 images
#
# The files of Lean are read-only for all users but root, so a container can
# run with `--read-only` and with `--user`.
ARG BASE=ghcr.io/tamnd/zan:latest
FROM ${BASE}

ARG LEAN

# The home directory of another user does not have the settings of root.
ENV ZAN_CONFIG_DIR=/etc/zan
RUN zan toolchain install "${LEAN}" \
    && zan toolchain default "${LEAN}" \
    && lean --version
