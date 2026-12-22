# The image has zan, the `lean` and `lake` commands, and git. It has no
# version of Lean: zan downloads the one that the project asks for.
#
# The release workflow puts the static binaries and the licenses in dist/<arch>/.
#
#   docker run --rm -it -v "$PWD:/work" -v zan:/zan ghcr.io/tamnd/zan lake build
FROM debian:trixie-slim

ARG TARGETARCH

# Lake uses git and curl. A mounted project often has another owner, and git
# refuses to work in it without `safe.directory`.
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl git \
    && rm -rf /var/lib/apt/lists/* \
    && git config --system --add safe.directory '*'

# Symlinks, because a hard link to a file of an earlier layer is a copy.
COPY dist/${TARGETARCH}/LICENSE dist/${TARGETARCH}/THIRD_PARTY_LICENSES.txt /usr/share/doc/zan/
COPY --chmod=755 dist/${TARGETARCH}/zan /usr/local/bin/zan
RUN cd /usr/local/bin \
    && for name in zanx lean lake leanc leanmake leanchecker lean-beam lean-beam-mcp; do \
        ln -s zan "$name"; \
    done \
    && zan --version

# Keep the versions of Lean and the downloads in one place, for a volume.
ENV ZAN_CACHE_DIR=/zan
WORKDIR /work
CMD ["bash"]
