# A trial image. It is never pushed.
ARG ZAN=0.0.11
FROM ghcr.io/tamnd/zan:${ZAN} AS lean
ARG LEAN
RUN zan toolchain install ${LEAN} && zan toolchain default ${LEAN}
FROM lean AS mathlib
ARG LEAN
ARG MODE=copy
RUN ZAN_LINK_MODE=${MODE} zan new /opt/mathlib --mathlib=${LEAN} \
    && du -sm /zan/* /opt/mathlib/.lake/* | sort -rn | head -20 \
    && find /zan -name '*.ltar' -delete
