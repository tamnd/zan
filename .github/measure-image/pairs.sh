#!/usr/bin/env bash
# pairs.sh OLD NEW LEAN : what the record adds to a get, and the time of the proof
set -u
OLD=$1 NEW=$2 LEAN=$3; export ZAN_CACHE_DIR="$HOME/store"
now() { python3 -c 'import time;print(time.time())'; }
cold() { sync; if [ "$(uname)" = Darwin ]; then sudo purge; else echo 3 | sudo tee /proc/sys/vm/drop_caches > /dev/null; fi; }
one() { # LABEL BIN ARGS...
  local l=$1 b=$2 s e c; shift 2; s=$(now); "$b" "$@" > /tmp/o 2>&1; c=$?; e=$(now)
  echo "T|$l|$(python3 -c "print(round($e-$s,3))")|$c|$(grep -o 'A7 [a-z]* [0-9.]*' /tmp/o | tr '\n' ' ')" | tee -a /tmp/times; [ $c = 0 ] || tail -5 /tmp/o; }
cd ~ || exit; "$NEW" new base --mathlib="$LEAN" 2>&1 | tail -2; cd ~/base || exit
L=$(dirname "$(find "$ZAN_CACHE_DIR" -name '*.ltar' | head -1)"); echo "$L"; df -h ~ | tail -1; getconf _NPROCESSORS_ONLN
fresh() { rm -f .lake/zan/mathlib-cache-v1; }
wipe() { rm -rf .lake/zan .lake/build .lake/packages/*/.lake/build; }
for i in 1 2 3 4 5; do
  for n in old new; do [ $n = old ] && B=$OLD || B=$NEW
    wipe; one "full $n" "$B" cache get --offline; done; done
for i in 1 2 3 4 5; do
  fresh; one "nothing old" "$OLD" cache get --offline
  fresh; one "nothing new" "$NEW" cache get --offline
  fresh; rm .lake/zan/mathlib-unpacked-v1; one "nothing new, no record" "$NEW" cache get --offline
  one "stamp old" "$OLD" cache get --offline; one "stamp new" "$NEW" cache get --offline
done
mv "$L" "$L.off"; mkdir "$L"
for i in 1 2 3 4 5; do fresh; one "proof warm" "$NEW" cache get --offline; done
for i in 1 2 3; do fresh; cold; one "proof cold" "$NEW" cache get --offline; done
for i in 1 2 3; do fresh; rm -rf "$L"; mkdir "$L"; one "download old" "$OLD" cache get; done
rm -rf "$L"; mv "$L.off" "$L"
python3 - <<'P'
import statistics as s,collections as c
d=c.defaultdict(list); r=c.defaultdict(list)
for l in open('/tmp/times'):
    _,k,t,code,x=l.rstrip('\n').split('|'); d[k].append(float(t)); w=x.split()
    for i in range(0,len(w)-2,3): r[k+' : '+w[i+1]].append(float(w[i+2]))
for x in (d,r):
    for k,v in x.items(): print('RESULT median %-36s %8.3f s  %s'%(k,s.median(v),v))
P
