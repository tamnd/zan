//! The ProofWidgets lakefiles whose `widgetJsAll` job zan computes. The
//! fixtures are the `lakefile.lean` of ProofWidgets4 at the commits
//! 2f0f352 and df72b02. The digests come from `sha256sum`, not from zan.

use std::path::Path;

use zan_trace::{is_known_widget_lakefile, lakefile_digest};

fn fixture(name: &str) -> Vec<u8> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/proofwidgets")
        .join(name);
    std::fs::read(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

#[test]
fn the_two_tested_lakefiles_are_known() {
    for (name, digest) in [
        (
            "lakefile-2f0f352.lean",
            "6595d250dd00c32ded9338d93f203d845a84826e5e6b4ed1c2407688b1da7f6d",
        ),
        (
            "lakefile-df72b02.lean",
            "0a319fffbf511dab4c3307dc105f8e8fdb4f6160020995cef5f442061cc0abca",
        ),
    ] {
        let bytes = fixture(name);
        assert!(!bytes.contains(&b'\r'), "{name}");
        assert_eq!(lakefile_digest(&bytes), digest, "{name}");
        assert!(is_known_widget_lakefile(digest), "{name}");
        // Lean reads CRLF as LF, so the file with CRLF is the same.
        let crlf: Vec<u8> = bytes
            .iter()
            .flat_map(|&b| {
                if b == b'\n' {
                    vec![b'\r', b'\n']
                } else {
                    vec![b]
                }
            })
            .collect();
        assert_eq!(lakefile_digest(&crlf), digest, "{name}");
        // Any other edit, a comment too, gives a lakefile that zan does not
        // know.
        let mut edited = bytes.clone();
        edited.extend_from_slice(b"-- a comment\n");
        assert!(
            !is_known_widget_lakefile(&lakefile_digest(&edited)),
            "{name}"
        );
    }
}
