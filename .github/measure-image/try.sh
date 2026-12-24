#!/usr/bin/env bash
# Try a trial image with no network. Usage: try.sh VARIANT
set -u
V=$1
W=$(mktemp -d); chmod 755 "$W"
mkdir "$W/p"; docker run --rm --network none trial sh -c 'cd /opt/base && tar -cf - --exclude=.lake --exclude=.git .' | tar -C "$W/p" -xf -
printf 'import Mathlib\nexample (a b : ℝ) (h : a ≤ b) : a - b ≤ 0 := by linarith\nexample : Nat.Prime 97 := by norm_num\n' > "$W/p/Base.lean"
cat "$W/p/lakefile.toml"; docker run --rm trial sh -c 'du -sm /zan/* /opt/base'
try() { # NAME SCRIPT DOCKER-OPTIONS...
    name=$1 script=$2; shift 2
    sudo rm -rf "$W/in"; cp -r "$W/p" "$W/in"; chmod -R a+rwX "$W/in"
    /usr/bin/time -f '%e s' -o /tmp/tt timeout 900 docker run --rm --network none -v "$W/in:/in" "$@" trial bash -c "$script" > /tmp/to 2>&1
    echo "RESULT $V, $name: exit $? $(tail -1 /tmp/tt)"; tail -5 /tmp/to | cut -c1-300
}
IN='cp -r /in/. /opt/base/ && cd /opt/base'
LINK='cd /in && mkdir -p .lake && ln -s /opt/base/.lake/packages .lake/packages'
RO=(--read-only --tmpfs /tmp:exec -e HOME=/tmp)
U=(--user 1000:1000)
SHOW='&& test -f .lake/build/lib/lean/Base.olean'
if [ "$V" != packed ]; then
    try "warm up, copied, lake" "$IN && lake build $SHOW"
    try "copied, lake" "$IN && lake build $SHOW"
    try "copied, zan build" "$IN && zan build $SHOW"
    try "copied, zan sync --offline" "$IN && zan sync --offline"
    try "copied, zan cache get" "$IN && zan cache get --offline"
    try "mounted, symlink, lake" "$LINK && lake build $SHOW"
    try "mounted, symlink, read-only, lake" "$LINK && lake build $SHOW" "${RO[@]}"
    try "mounted, symlink, read-only, user 1000, lake" "$LINK && lake build $SHOW" "${RO[@]}" "${U[@]}"
    try "mounted, symlink, read-only, user 1000, zan build" "$LINK && zan build $SHOW" "${RO[@]}" "${U[@]}"
    try "mounted, symlink, read-only, user 1000, Lake of the toolchain" "$LINK && \$(zan toolchain which lake) build $SHOW" "${RO[@]}" "${U[@]}"
    try "mounted, symlink, read-only, user 1000, lake env lean" "$LINK && lake env lean Base.lean" "${RO[@]}" "${U[@]}"
    try "mounted, symlink, user 1000, lake" "$LINK && lake build $SHOW" "${U[@]}" -e HOME=/tmp
fi
try "mounted, no packages, zan sync --offline, lake" "cd /in && time zan sync --offline && lake build $SHOW"
try "mounted, no packages, hardlink, zan sync --offline, lake" "cd /in && export ZAN_LINK_MODE=hardlink && time zan sync --offline && lake build $SHOW"
try "mounted, no packages, user 1000, zan sync --offline, lake" "cd /in && time zan sync --offline && lake build $SHOW" "${U[@]}" -e HOME=/tmp
try "mounted, no packages, read-only, user 1000, zan sync --offline, lake" "cd /in && time zan sync --offline && lake build $SHOW" "${RO[@]}" "${U[@]}"
try "no packages, no zan sync, lake (must fail)" "cd /in && lake build $SHOW"
sudo rm -rf "$W/in"

echo "== a derived image"
derive() { # NAME RUN-LINE
    mkdir -p "$W/d"; rm -rf "$W/d/p"; cp -r "$W/p" "$W/d/p"
    printf 'FROM trial\nCOPY p /work\nWORKDIR /work\nRUN --network=none %s\n' "$2" > "$W/d/Dockerfile"
    docker build --progress=plain -t derived "$W/d" > /tmp/do 2>&1; echo "RESULT $V, derived, $1: exit $?"
    docker history --format '{{.Size}} {{.CreatedBy}}' --no-trunc derived 2>/dev/null | head -2 | cut -c1-150 || tail -5 /tmp/do | cut -c1-300
    docker rmi -f derived > /dev/null 2>&1; docker builder prune -af > /dev/null 2>&1
}
if [ "$V" = packed ]; then
    derive "zan sync --offline" "zan sync --offline && lake build"
else
    derive "symlink to the packages" "mkdir .lake && ln -s /opt/base/.lake/packages .lake/packages && lake build"
    derive "hard links to the packages" "mkdir .lake && cp -al /opt/base/.lake/packages .lake/packages && lake build"
fi
[ "$V" = hardlink ] && derive "zan sync --offline, link mode hardlink" "ZAN_LINK_MODE=hardlink zan sync --offline && lake build"
echo "== the image"
docker history --format '{{.Size}} {{.CreatedBy}}' trial | head -6; docker image inspect trial --format '{{.Size}}'
docker save trial | tar -xO index.json | head -c 600; echo
mkdir "$W/save" && docker save trial | tar -C "$W/save" -xf - && find "$W/save/blobs" -type f -size +1M -printf 'RESULT blob %s\n' | sort -k3 -n
