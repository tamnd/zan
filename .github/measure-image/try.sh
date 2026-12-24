#!/usr/bin/env bash
# Try the trial images with no network. Usage: try.sh LEAN
set -u
LEAN=$1
W=$(mktemp -d); chmod 755 "$W"
mk() { # DIR: a user project with the same Mathlib tag and no .lake
    mkdir -p "$1"; docker run --rm --network none trial-copy sh -c 'cd /opt/mathlib && tar -cf - --exclude=.lake --exclude=.git .' | tar -C "$1" -xf -
    lib=$(cd "$1" && ls -- *.lean | grep -v lakefile | head -1)
    printf 'import Mathlib\nexample (a b : ℝ) (h : a ≤ b) : a - b ≤ 0 := by linarith\nexample : Nat.Prime 97 := by norm_num\n' > "$1/$lib"
}
mk "$W/p"; ls -la "$W/p"; cat "$W/p"/lakefile* "$W/p"/*.lean
try() { # NAME IMAGE SCRIPT DOCKER-OPTIONS...
    name=$1 image=$2 script=$3; shift 3
    rm -rf "$W/in"; cp -r "$W/p" "$W/in"; chmod -R a+rwX "$W/in"
    /usr/bin/time -f '%e s' -o /tmp/tt timeout 900 docker run --rm --network none -v "$W/in:/in" "$@" "$image" bash -c "$script" > /tmp/to 2>&1
    echo "RESULT $name: exit $? $(tail -1 /tmp/tt)"; tail -6 /tmp/to | cut -c1-300; sudo rm -rf "$W/in"
}
IN='cp -r /in/. /opt/mathlib/ && cd /opt/mathlib'
LINK='cd /in && mkdir -p .lake && ln -s /opt/mathlib/.lake/packages .lake/packages'
RO=(--read-only --tmpfs /tmp:exec -e HOME=/tmp)
for i in copy hardlink; do
    try "$i, project copied into the image, lake" "trial-$i" "$IN && lake build"
    try "$i, project copied into the image, zan" "trial-$i" "$IN && zan build"
    try "$i, zan sync --offline" "trial-$i" "$IN && zan sync --offline"
    try "$i, mounted project, packages a symlink, lake" "trial-$i" "$LINK && lake build"
    try "$i, the same, read-only root" "trial-$i" "$LINK && lake build" "${RO[@]}"
    try "$i, the same, read-only root, user 1000, lake" "trial-$i" "$LINK && lake build" "${RO[@]}" --user 1000:1000
    try "$i, the same, read-only root, user 1000, zan" "trial-$i" "$LINK && zan build" "${RO[@]}" --user 1000:1000
    try "$i, the same, read-only root, user 1000, Lake of the toolchain" "trial-$i" "$LINK && \$(zan toolchain which lake) build" "${RO[@]}" --user 1000:1000
    try "$i, the same, read-only root, user 1000, lake env lean" "trial-$i" "$LINK && lake env lean *.lean" "${RO[@]}" --user 1000:1000
done
try "packages gone, no network: this must fail" trial-copy "$LINK && rm .lake/packages && lake build"

echo "== a derived image"
derive() { # NAME IMAGE RUN-LINE
    mkdir -p "$W/d"; rm -rf "$W/d/p"; cp -r "$W/p" "$W/d/p"
    printf 'FROM %s\nCOPY p /work\nWORKDIR /work\nRUN --network=none %s\n' "$2" "$3" > "$W/d/Dockerfile"
    docker build -q -t derived "$W/d" > /tmp/do 2>&1; echo "RESULT derived $1: exit $?"; tail -3 /tmp/do | cut -c1-300
    docker history --format '{{.Size}} {{.CreatedBy}}' --no-trunc derived 2>/dev/null | head -2 | cut -c1-150
    docker rmi -f derived > /dev/null 2>&1
}
derive "symlink to the packages" trial-copy "mkdir .lake && ln -s /opt/mathlib/.lake/packages .lake/packages && lake build"
derive "hard links to the packages" trial-copy "mkdir .lake && cp -al /opt/mathlib/.lake/packages .lake/packages && lake build"
derive "a copy of the packages" trial-copy "mkdir .lake && cp -a /opt/mathlib/.lake/packages .lake/packages && lake build"
derive "zan sync --offline, link mode hardlink" trial-hardlink "ZAN_LINK_MODE=hardlink zan sync --offline && lake build"
echo "== the images"
for i in lean copy hardlink; do echo "trial-$i"; docker history --format '{{.Size}} {{.CreatedBy}}' "trial-$i" | head -4; docker image inspect "trial-$i" --format '{{.Size}}'; done
