#!/usr/bin/env bash
# build.sh : ~/zan-old from main and ~/zan-new from get-in-place, which prints the time of its two new steps
set -eu
export CARGO_INCREMENTAL=0 CARGO_PROFILE_RELEASE_LTO=off CARGO_PROFILE_RELEASE_CODEGEN_UNITS=16 CARGO_TARGET_DIR=$HOME/t
git clone -q -b get-in-place https://github.com/tamnd/zan ~/src; cd ~/src
new=$(git rev-parse HEAD); old=$(git merge-base HEAD origin/main); echo "old $old new $new"
git checkout -q "$old"; cargo build -q --release -p zan; cp ~/t/release/zan ~/zan-old
git checkout -q "$new"
python3 - <<'P'
p='crates/zan-cache-mathlib/src/lib.rs'; s=open(p).read()
def w(a,b):
    global s; assert s.count(a)==1,a; s=s.replace(a,b)
w('    let proven = prove(project, options, &unpacked, &to_download, threads, report)?;','    let a7 = std::time::Instant::now();\n    let proven = prove(project, options, &unpacked, &to_download, threads, report)?;\n    eprintln!("A7 prove {:.3}", a7.elapsed().as_secs_f64());')
w('        unpacked.save(','        let a7 = std::time::Instant::now();\n        unpacked.save(')
i=s.index('        unpacked.save('); j=s.index(');\n',i)+3
s=s[:j]+'        eprintln!("A7 save {:.3}", a7.elapsed().as_secs_f64());\n'+s[j:]
open(p,'w').write(s)
P
touch crates/zan-cache-mathlib/src/lib.rs
cargo build -q --release -p zan; cp ~/t/release/zan ~/zan-new; ls -la ~/zan-*
