//! Copy real files into `corpus`, so that the tests start from good input.

use std::fs;
use std::path::{Path, PathBuf};

use zan_catalogue::Platform;
use zan_pack::{Archive, Index};
use zan_store::{Entry, ObjectId, Tree};

/// The test, the directory in `crates` with its files, and the ending of
/// their names.
const FILES: [(&str, &str, &str); 15] = [
    ("catalogue", "zan-catalogue/data", ".bin"),
    ("imports", "zan-cache-mathlib/tests/fixtures", ".lean"),
    ("json", "zan-manifest/tests/fixtures/corpus", ".json"),
    ("json", "zan-trace/tests/fixtures/setup", ".header"),
    ("json", "zan-trace/tests/fixtures/setup", ".out"),
    ("lakefile", "zan-lakefile/tests/golden", ".toml"),
    ("lakefile", "zan-lakefile/tests/golden", "lakefile.lean"),
    ("lakefile", "zan-lakefile/tests/lake", ".toml"),
    ("lakefile", "zan-trace/tests/fixtures", ".toml"),
    ("lakefile", "zan-trace/tests/fixtures", "lakefile.lean"),
    ("manifest", "zan-manifest/tests/fixtures", ".json"),
    ("olean", "zan-olean/tests/fixtures", ".olean"),
    ("trace", "zan-trace/tests/fixtures", ".trace"),
    ("trace", "zan-trace/tests/fixtures", ".hash"),
    ("version", "zan-version/tests/fixtures", "-tags.txt"),
];

const TEXTS: [(&str, &str); 20] = [
    ("hash", "import Lean\r\n\r\ndef x := 1\n"),
    ("hash", "00000000000006bb"),
    ("paths", ".lake/packages\nmathlib"),
    ("paths", ".lake/packages\n../../x/.git/hooks"),
    ("paths", "./deps//q/\n/opt/a:b/con.txt/c."),
    ("store", STEPS),
    (
        "version",
        "4.37.1\n4.38.0-rc2\n4.38.0-rc10\n>=4.0.0, <5\n^1.2 || 2.*",
    ),
    (
        "version",
        "leanprover/lean4:v4.37.1\nnightly-2026-12-20\npr-release-12345",
    ),
    (
        "imports",
        "module\n\npublic import A.B\nmeta import all «c d».E -- text\n/- a /- b -/ -/\ndef x := 1",
    ),
    ("imports", "prelude\nimport Init.Prelude"),
    ("imports", "«a.b».c.1"),
    (
        "config",
        "version = \"12\"\ndefault_toolchain = \"stable\"\n[overrides]\n\"/a\" = \"leanprover/lean4:v4.37.1\"\n",
    ),
    (
        "config",
        "zan-toolchain 1\nname leanprover/lean4:v4.37.1\ntree 0000000000000000000000000000000000000000000000000000000000000000\nfiles 1\nbytes 2\n",
    ),
    ("config", "tcp:127.0.0.1:80"),
    ("config", "git@github.com:a/b.git"),
    ("web", "2026-12-20T10:11:12Z"),
    ("web", "lean-4.37.1-linux_aarch64.tar.zst"),
    (
        "web",
        "[{\"tag_name\":\"v0.6.0\",\"draft\":false,\"prerelease\":false,\"assets\":[{\"name\":\"zan.zip\"}]}]",
    ),
    (
        "web",
        "0000000000000000000000000000000000000000000000000000000000000000  zan.zip\n",
    ),
    (
        "probe",
        "{\"schema\":\"zan-probe/1\",\"probe\":{\"epoch\":3,\"lean_githash\":\"0\"},\"requires\":[{\"name\":\"a\",\"scope\":\"\",\"version\":null,\"src\":null,\"options\":{},\"static\":true,\"pos\":null}]}",
    ),
];

/// Steps for the test of the store: three bytes for each.
const STEPS: &str = "\0\x01\0\0\x02\x01\x02\x06\x04\x04\0\0\x07\x01\0\0\x01\0\
    \x04\0\0\x05\0\0\x06\0\x01\x06\0\0\x06\x01\0";

fn main() {
    let here = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut seeds = Seeds {
        corpus: here.join("corpus"),
        count: 0,
    };
    for (test, dir, ending) in FILES {
        let mut found = Vec::new();
        find(&here.join("../crates").join(dir), ending, &mut found);
        assert!(!found.is_empty(), "no {ending} in {dir}");
        for file in found {
            let data = fs::read(file).expect("a file");
            // A test with large inputs is slow.
            if data.len() < 1 << 17 {
                seeds.add(test, &data);
            }
        }
    }
    for (test, text) in TEXTS {
        seeds.add(test, text.as_bytes());
    }
    seeds.add("tree", &tree());
    seeds.add("pack", &pack());
    // A directory, a file in it, and a link to the file.
    seeds.add(
        "archive",
        b"\x06\x81\0\0\0\0\x01\x03\0\x05\x09\x04\x01\x13\0",
    );
    println!("{} files", seeds.count);
}

struct Seeds {
    corpus: PathBuf,
    count: usize,
}

impl Seeds {
    fn add(&mut self, test: &str, data: &[u8]) {
        let dir = self.corpus.join(test);
        fs::create_dir_all(&dir).expect("a directory");
        fs::write(dir.join(format!("seed-{}", self.count)), data).expect("a file");
        self.count += 1;
    }
}

fn find(dir: &Path, ending: &str, found: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).expect("a directory") {
        let file = entry.expect("an entry").path();
        if file.is_dir() {
            find(&file, ending, found);
        } else if file.to_string_lossy().ends_with(ending) {
            found.push(file);
        }
    }
}

fn tree() -> Vec<u8> {
    let entries = vec![
        Entry::dir("bin"),
        Entry::file("bin/lean", ObjectId([7; 32]), true),
        Entry::symlink("lean", "bin/lean"),
    ];
    Tree::new(entries).expect("a tree").encode()
}

/// The index of a bundle with small parts, and the start of the first part.
fn pack() -> Vec<u8> {
    let platform = Platform::parse("linux").expect("a platform");
    let asset = "lean-4.37.1-linux.tar.zst";
    let archive = Archive {
        platform,
        asset: asset.to_owned(),
        sha256: "00".repeat(32).parse().expect("a hash"),
    };
    let sizes = vec![
        (zan_pack::zan_path(platform), 3),
        (zan_pack::toolchain_path(asset), 3),
        (zan_pack::ltar_path(1), 3),
    ];
    let name = "leanprover/lean4:v4.37.1".to_owned();
    let index = Index::plan("0.6.0".to_owned(), name, vec![archive], Vec::new(), sizes);
    let mut out = index.expect("an index").encode().into_bytes();
    out.extend_from_slice(b"\0\0abc");
    out
}
