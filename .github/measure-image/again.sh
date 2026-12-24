#!/usr/bin/env bash
# Try a trial image with no network. Usage: again.sh VARIANT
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
    echo "RESULT $V, $name: exit $? $(tail -1 /tmp/tt)"; grep -vE "^warning: Base|designed for use" /tmp/to | cut -c1-300 | head -${LINES_:-12}; echo ...; tail -3 /tmp/to | cut -c1-300
}
IN='cp -r /in/. /opt/base/ && cd /opt/base'
LINK='cd /in && mkdir -p .lake && ln -s /opt/base/.lake/packages .lake/packages'
RO=(--read-only --tmpfs /tmp:exec -e HOME=/tmp)
U=(--user 1000:1000)
SHOW='&& test -f .lake/build/lib/lean/Base.olean'
case $V in
copy)
    LINES_=60 try "read-only root, uid 0" "$LINK && lake build $SHOW" "${RO[@]}"
    LINES_=60 try "read-only root, uid 0, zan" "$LINK && zan build $SHOW" "${RO[@]}"
    LINES_=60 try "writes of lake build" "touch /tmp/m; $LINK && lake build > /dev/null 2>&1; echo exit \$?; find /opt /zan -newer /tmp/m \( -type f -o -type d \) | head -50"
    ;;
warm)
    try "writes of lake build" "touch /tmp/m; $LINK && lake build > /dev/null 2>&1; echo exit \$?; find /opt /zan -newer /tmp/m \( -type f -o -type d \) | head -50"
    try "read-only, lake" "$LINK && lake build $SHOW" "${RO[@]}"
    try "read-only, user 1000, lake" "$LINK && lake build $SHOW" "${RO[@]}" "${U[@]}"
    try "read-only, user 1000, lake again" "$LINK && lake build $SHOW" "${RO[@]}" "${U[@]}"
    try "read-only, user 1000, zan build" "$LINK && zan build $SHOW" "${RO[@]}" "${U[@]}"
    try "read-only, user 1000, Lake of the toolchain" "$LINK && \$(zan toolchain which lake) build $SHOW" "${RO[@]}" "${U[@]}"
    try "read-only, user 1000, lake env lean" "$LINK && lake env lean Base.lean" "${RO[@]}" "${U[@]}"
    try "read-only, user 1000, lake exe" "cd /tmp && zan new e > /dev/null && cd e && ls && lake exe e" "${RO[@]}" "${U[@]}"
    try "one lean, no Lake" "cd /in && P=\$(ls -d /opt/base/.lake/packages/*/.lake/build/lib/lean | paste -sd:) && LEAN_PATH=\$P lean Base.lean" "${RO[@]}" "${U[@]}"
    ;;
packedopen)
    try "user 1000, sync --offline, lake" "cd /in && time zan sync --offline && lake build $SHOW" "${U[@]}" -e HOME=/tmp
    try "user 1000, hardlink, sync --offline, lake" "cd /in && export ZAN_LINK_MODE=hardlink && time zan sync --offline && lake build $SHOW" "${U[@]}" -e HOME=/tmp
    try "read-only, user 1000, sync --offline, lake" "cd /in && time zan sync --offline && lake build $SHOW" "${RO[@]}" "${U[@]}"
    try "read-only, uid 0, sync --offline, lake" "cd /in && time zan sync --offline && lake build $SHOW" "${RO[@]}"
    ;;
esac
echo "== pull"
docker run -d -p 5000:5000 --name reg registry:2 > /dev/null; sleep 3
docker tag trial localhost:5000/trial; docker push -q localhost:5000/trial
docker rmi -f trial localhost:5000/trial > /dev/null; docker builder prune -af > /dev/null; docker image prune -af > /dev/null
sync; echo 3 | sudo tee /proc/sys/vm/drop_caches > /dev/null
/usr/bin/time -f "RESULT $V: docker pull from the same machine %e s" docker pull -q localhost:5000/trial
