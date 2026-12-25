#!/usr/bin/env bash
# store.sh OLD NEW LEAN : the commands with a store of another user and with a read-only store
set -u
OLD=$1 NEW=$2 LEAN=$3
sudo mkdir -m 777 /zan /w; export ZAN_CACHE_DIR=/zan; cd /w || exit
"$NEW" new base --mathlib="$LEAN" 2>&1 | tail -3
(cd base && "$NEW" build 2>&1 | tail -3; "$NEW" plan 2>&1 | tail -5)
ls -la /zan; find /zan -name '*.lock' | head -40
sudo useradd -m other; sudo chown -R root:root /zan; sudo chmod -R go-w,a+rX /zan
sudo cp "$OLD" /usr/local/bin/zan-old; sudo cp "$NEW" /usr/local/bin/zan-new
as() { local b=$1 d=$2; shift 2
  echo "::group::$b $*"; sudo -u other env -i PATH=/usr/local/bin:/usr/bin:/bin HOME=/home/other ZAN_CACHE_DIR=/zan ${X:-A=1} sh -c 'cd "$1"; shift; "$@"' sh "$d" "$b" "$@" > /tmp/out 2>&1; local c=$?
  tail -30 /tmp/out; echo "::endgroup::"; echo "RESULT $S | $b $* | exit $c"; grep -E '^(error|warning|hint|  cause)' /tmp/out | sort | uniq -c | head -12; }
all() { for b in zan-old zan-new; do
    sudo rm -rf /c; sudo mkdir -m 777 /c; sudo cp -r /w/base /c/p; sudo chown -R other /c/p
    as $b /c/p sync --offline; as $b /c/p cache get --offline; as $b /c/p build; as $b /c/p plan; as $b /c/p cache size
    as $b /c/p gc --dry-run
    sudo rm -rf /c/p/.lake/packages/batteries; as $b /c/p sync --offline
    as $b /c toolchain install v4.30.0
    as $b /c new y
  done; }
S="store of root"; all
sudo mount --bind /zan /zan; sudo mount -o remount,ro,bind /zan; S="read-only mount"; all
echo "== a new store that cannot be made"
sudo umount /zan; S="no store"; for b in zan-old zan-new; do X=ZAN_CACHE_DIR=/root-only/zan; sudo mkdir -p /root-only; as $b /c toolchain list; as $b /c new z; done
echo "== a gc of the owner while another user holds the lock"
X=A=1; ls -la /zan/.lock; sudo -u other flock -s /zan/.lock sleep 20 & sleep 1; time sudo env ZAN_CACHE_DIR=/zan /usr/local/bin/zan-new cache prune; wait
