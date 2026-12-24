# A trial image. It is never pushed.
ARG ZAN=0.0.11
FROM ghcr.io/tamnd/zan:${ZAN} AS lean
ARG LEAN
RUN zan toolchain install ${LEAN} && zan toolchain default ${LEAN}
FROM lean AS copy
ARG LEAN
RUN zan new /opt/base --mathlib=${LEAN} && find /zan -name '*.ltar' -delete
FROM lean AS hardlink
ARG LEAN
RUN ZAN_LINK_MODE=hardlink zan new /opt/base --mathlib=${LEAN} && find /zan -name '*.ltar' -delete
FROM lean AS packed
ARG LEAN
RUN zan new /opt/base --mathlib=${LEAN} && rm -rf /opt/base/.lake
FROM lean AS warm
ARG LEAN
RUN zan new /opt/base --mathlib=${LEAN} && find /zan -name '*.ltar' -delete \
    && cd /opt/base && find .lake -type f -printf '%m\n' | sort | uniq -c \
    && echo 'import Mathlib' > Base.lean && touch /tmp/mark && lake build \
    && find .lake/packages -newer /tmp/mark -type f | head -30 \
    && rm -rf .lake/build && chmod -R a+rX /opt/base /zan
FROM lean AS packedopen
ARG LEAN
RUN zan new /opt/base --mathlib=${LEAN} && rm -rf /opt/base/.lake && chmod -R a+rwX /zan
