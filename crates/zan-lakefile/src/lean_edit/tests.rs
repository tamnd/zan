use super::lex::{Kind, lex};
use super::*;
use crate::edit::EditError;

const HEAD: &str = "import Lake\nopen Lake DSL\n\npackage foo\n\n";

fn set(text: &str, name: &str, old: &str, new: &str) -> Result<LeanEdited, Box<LeanEditError>> {
    set_lean_require_rev("lakefile.lean", text, name, old, new)
}

fn refusal(text: &str, name: &str, old: &str) -> (Option<usize>, LeanRefusal) {
    let err = *set(text, name, old, "new").unwrap_err();
    (err.line, err.reason)
}

/// The text of the tokens that are not symbols.
fn words(text: &str) -> Vec<&str> {
    lex(text)
        .unwrap()
        .into_iter()
        .filter(|t| t.kind != Kind::Sym)
        .map(|t| &text[t.span])
        .collect()
}

#[test]
fn the_scanner_skips_comments_and_reads_strings() {
    let text = "/- a /- nested -/ require x -/ -- require y\nrequire «doc-gen4» 'x' '\"' \"a\\\"b\" s!\"{f \"}\"}\" r#\"require \"z\"\"# A.«b c».d x' 12";
    assert_eq!(
        words(text),
        [
            "require",
            "«doc-gen4»",
            "'x'",
            "'\"'",
            "\"a\\\"b\"",
            "s!\"{f \"}\"}\"",
            "r#\"require \"z\"\"#",
            "A.«b c».d",
            "x'",
            "12"
        ]
    );
    let tokens = lex("x \"a\\\"b\\n\\x41\\\n   c\"").unwrap();
    assert_eq!(tokens[1].kind, Kind::Str(Some("a\"b\nAc".to_owned())));
    assert!(tokens[0].col0 && !tokens[1].col0);
}

#[test]
fn the_scanner_gives_the_line_of_text_with_no_end() {
    for (text, line, what) in [
        ("a\n/- b\n", 2, "a comment"),
        ("a\nb \"c\n", 2, "a string"),
        ("\n\nx «y", 3, "a `«` name"),
        ("s!\"{\"}\"", 1, "an interpolated string"),
    ] {
        let err = lex(text).unwrap_err();
        assert_eq!((err.line, err.what), (line, what), "{text}");
    }
}

#[test]
fn the_requires_are_listed_in_order() {
    let text = format!(
        "{HEAD}require a from git \"u\" @ \"v1\"\nrequire \"s\" / \"b\" @ git rev\n  require c\nrequire «d-e» from \"../d\"\n"
    );
    let found: Vec<_> = lean_requires(&text)
        .unwrap()
        .into_iter()
        .map(|r| (r.line, r.name.map(|n| n.plain()), r.rev))
        .collect();
    assert_eq!(
        found,
        [
            (6, Some("a".to_owned()), Some("v1".to_owned())),
            (7, Some("b".to_owned()), None),
            (8, None, None),
            (9, Some("d-e".to_owned()), None),
        ]
    );
    assert_eq!(lean_requires("require a /- x"), None);
}

#[test]
fn a_reservoir_revision_changes_in_its_quotes() {
    let text = format!(
        "{HEAD}require \"leanprover-community\" / \"batteries\" @ git \"v4.37.1\"\nrequire mathlib from git\n  \"https://github.com/leanprover-community/mathlib4\" @ \"v4.37.1\"\n\n@[default_target]\nlean_lib Foo\n"
    );
    let edited = set(&text, "batteries", "v4.37.1", "v4.38.0").unwrap();
    assert_eq!(edited.text, text.replacen("v4.37.1", "v4.38.0", 1));
    assert_eq!(edited.line, 6);
    assert_eq!(edited.change.to_string(), "rev \"v4.37.1\" → \"v4.38.0\"");

    let edited = set(&text, "mathlib", "v4.37.1", "v4.38.0").unwrap();
    let want = format!(
        "{HEAD}require \"leanprover-community\" / \"batteries\" @ git \"v4.37.1\"\nrequire mathlib from git\n  \"https://github.com/leanprover-community/mathlib4\" @ \"v4.38.0\"\n\n@[default_target]\nlean_lib Foo\n"
    );
    assert_eq!(edited.text, want);
    assert_eq!(edited.line, 8);
}

#[test]
fn the_git_forms_change() {
    for (line, name) in [
        ("require batteries from git \"u\" @ \"old\"", "batteries"),
        ("require batteries from git \"u\"@\"old\"", "batteries"),
        (
            "require batteries from git \"u\" @ \"old\" / \"sub\" / \"dir\"",
            "batteries",
        ),
        (
            "require batteries from git \"u\" @ \"old\" with NameMap.empty",
            "batteries",
        ),
        ("require «doc-gen4» from git \"u\" @ \"old\"", "doc-gen4"),
        ("require \"doc-gen4\" from git \"u\" @ \"old\"", "doc-gen4"),
        ("require doc.gen from git \"u\" @ \"old\"", "doc.gen"),
        (
            "/-- doc -/\nrequire \"s\" / batteries @ git \"old\" with\n  .ofList [(`x, \"1\")]",
            "batteries",
        ),
    ] {
        let text = format!("{HEAD}{line}\n-- old\n");
        let edited = set(&text, name, "old", "v2").unwrap();
        assert_eq!(edited.text, text.replacen("\"old\"", "\"v2\"", 1), "{line}");
    }
}

#[test]
fn other_bytes_stay() {
    for text in [
        "\u{feff}require a from git \"u\" @ \"old\"",
        "import Lake\r\nrequire a from git \"u\" @ \"old\"\r\n-- x\r\n",
        "require a from git \"u\" @ \"old\" -- a comment",
    ] {
        let edited = set(text, "a", "old", "a\"b").unwrap();
        assert_eq!(edited.text, text.replace("\"old\"", "\"a\\\"b\""));
    }
}

#[test]
fn the_same_revision_gives_the_same_text() {
    let text = "require a from git \"u\" @ \"v1\"\n";
    let edited = set(text, "a", "v1", "v1").unwrap();
    assert_eq!(edited.text, text);
    assert_eq!(edited.change.before, edited.change.after);
}

#[test]
fn require_in_comments_and_strings_is_not_a_require() {
    let text = "/- require a from git \"u\" @ \"x\" -/\n-- require a from git \"u\" @ \"x\"\ndef s := \"\nrequire a from git \\\"u\\\" @ \\\"x\\\"\"\nrequire a from git \"u\" @ \"v1\"\n";
    let edited = set(text, "a", "v1", "v2").unwrap();
    assert_eq!(edited.line, 5);
}

#[test]
fn the_editor_refuses_what_it_cannot_read() {
    let r = |s: &str| format!("{HEAD}{s}\n");
    let cases: [(String, Option<usize>, LeanRefusal); 14] = [
        (
            r("require b from git \"u\" @ \"v1\""),
            None,
            LeanRefusal::NotFound,
        ),
        (
            r("require a from git \"u\" @ \"v1\"\nrequire a from git \"w\" @ \"v1\""),
            None,
            LeanRefusal::Several { lines: vec![6, 7] },
        ),
        (
            r("require a from git \"u\" @ rev"),
            Some(6),
            LeanRefusal::NotLiteral,
        ),
        (
            r("require a from git \"u\" @ s!\"v{n}\""),
            Some(6),
            LeanRefusal::NotLiteral,
        ),
        (
            r("require \"s\" / a @ git (get_config? rev).getD \"v1\""),
            Some(6),
            LeanRefusal::NotLiteral,
        ),
        (
            r("require a from git \"u\" @ \"v\\q\""),
            Some(6),
            LeanRefusal::NotLiteral,
        ),
        (
            r("require a from git \"u\""),
            Some(6),
            LeanRefusal::NoRevision {
                place: LeanRevPlace::AfterUrl,
            },
        ),
        (
            r("require a from \"..\" / \"a\""),
            Some(6),
            LeanRefusal::NoRevision {
                place: LeanRevPlace::Directory,
            },
        ),
        (
            r("require \"s\" / a with NameMap.empty"),
            Some(6),
            LeanRefusal::NoRevision {
                place: LeanRevPlace::AfterName,
            },
        ),
        (
            r("require \"s\" / a @ \"^1.0\""),
            Some(6),
            LeanRefusal::Form,
        ),
        (
            r("require a @ git \"v1\" from git \"u\" @ \"v1\""),
            Some(6),
            LeanRefusal::Form,
        ),
        (
            r("meta if get_config? doc = some \"on\" then\nrequire a from git \"u\" @ \"v1\""),
            Some(7),
            LeanRefusal::Form,
        ),
        (
            r("section\n  require a from git \"u\" @ \"v1\"\nend"),
            Some(7),
            LeanRefusal::UnknownRequire,
        ),
        (
            r("require a from git \"u\" @ \"v0\""),
            Some(6),
            LeanRefusal::OtherRevision {
                found: "v0".to_owned(),
            },
        ),
    ];
    for (text, line, reason) in cases {
        assert_eq!(refusal(&text, "a", "v1"), (line, reason), "{text}");
    }
    let (line, reason) = refusal("require a from git \"u\" @ \"v1\"\n/- x", "a", "v1");
    assert_eq!(
        (line, reason),
        (Some(2), LeanRefusal::Unreadable { what: "a comment" })
    );
}

#[test]
fn the_diagnostic_shows_the_text_to_change() {
    let text = format!("{HEAD}require a from git \"u\" @ rev\n");
    let d = set(&text, "a", "v4.37.1", "v4.38.0")
        .unwrap_err()
        .to_diagnostic();
    assert_eq!(d.code(), zan_errors::Code::LakefileLean);
    assert_eq!(
        d.message(),
        "lakefile.lean:6: the revision of a is not a plain string"
    );
    assert_eq!(d.details(), ["6 | require a from git \"u\" @ rev"]);

    let d = set(HEAD, "a", "v4.37.1", "v4.38.0")
        .unwrap_err()
        .to_diagnostic();
    assert_eq!(d.message(), "lakefile.lean: zan found no `require` of a");
    assert_eq!(d.details().len(), 0);
}

#[test]
fn each_refusal_has_its_hint() {
    let r = |s: &str| format!("{HEAD}{s}\n");
    let anywhere = "In lakefile.lean, change the revision of a from \"v1\" to \"v2\"";
    let cases = [
        (r("require b from git \"u\" @ \"v1\""), Some(anywhere)),
        (
            r("require a from git \"u\" @ \"v1\"\nrequire a from git \"w\" @ \"v1\""),
            Some(anywhere),
        ),
        (
            r("require b from git \"u\" @ \"v1\"\n  require c\nrequire a from git \"u\" @ \"v1\""),
            Some(anywhere),
        ),
        (r("require a from git \"u\" @ \"v1\"\n/- x"), Some(anywhere)),
        (
            r("meta if get_config? doc = some \"on\" then\nrequire a from git \"u\" @ \"v1\""),
            Some("In lakefile.lean:7, change the revision of a from \"v1\" to \"v2\""),
        ),
        (
            r("require a from git \"u\" @ rev"),
            Some("In lakefile.lean:6, change the revision of a to \"v2\""),
        ),
        (
            r("require a from git \"u\" / \"sub\""),
            Some("In lakefile.lean:6, add `@ \"v2\"` after the URL"),
        ),
        (
            r("require \"s\" / \"a\""),
            Some("In lakefile.lean:6, add `@ git \"v2\"` after the name"),
        ),
        (r("require a from \"../a\""), None),
        (
            r("require a from git \"u\" @ \"v0\""),
            Some("In lakefile.lean:6, change \"v0\" to \"v2\""),
        ),
    ];
    for (text, hint) in cases {
        let d = set(&text, "a", "v1", "v2").unwrap_err().to_diagnostic();
        let want: Vec<&str> = hint.into_iter().collect();
        assert_eq!(d.hints(), want, "{text}");
    }
    let d = set(&r("require a from \"../a\""), "a", "v1", "v2")
        .unwrap_err()
        .to_diagnostic();
    assert_eq!(
        d.message(),
        "lakefile.lean:6: the `require` of a names a directory, which has no revision"
    );
}

fn line(name: &str, source: NewSource, lake: u32) -> Result<String, EditError> {
    let new = NewRequire {
        name: name.to_owned(),
        source,
    };
    lean_require_line(&new, LakeVersion::new(lake))
}

fn reservoir(pin: Pin) -> NewSource {
    NewSource::Reservoir {
        scope: "leanprover-community".to_owned(),
        pin,
    }
}

#[test]
fn require_lines_have_the_shape_of_the_lake_release() {
    let git = |rev: Option<&str>, sub: Option<&str>| NewSource::Git {
        url: "https://github.com/a/b".to_owned(),
        rev: rev.map(str::to_owned),
        sub_dir: sub.map(str::to_owned),
    };
    let path = |copy| NewSource::Path {
        dir: "../b".to_owned(),
        copy,
    };
    let ok = [
        (
            line("batteries", reservoir(Pin::Rev("v4.37.1".to_owned())), 37),
            r#"require "leanprover-community" / "batteries" @ git "v4.37.1""#,
        ),
        (
            line("batteries", reservoir(Pin::Version("^1.2".to_owned())), 37),
            r#"require "leanprover-community" / "batteries" @ "^1.2""#,
        ),
        (
            line("batteries", reservoir(Pin::None), 16),
            r#"require "leanprover-community" / "batteries""#,
        ),
        (
            line("b", git(Some("v1"), Some("sub")), 37),
            r#"require "b" from git "https://github.com/a/b" @ "v1" / "sub""#,
        ),
        (
            line("b", git(Some("v1"), None), 9),
            r#"require b from git "https://github.com/a/b" @ "v1""#,
        ),
        (
            line("Foo.b", git(None, None), 9),
            r#"require Foo.b from git "https://github.com/a/b""#,
        ),
        (
            line("Foo.b", git(None, None), 16),
            r#"require Foo.b from git "https://github.com/a/b""#,
        ),
        (line("b", path(false), 9), r#"require b from "../b""#),
        (
            line("doc-gen4", path(true), 35),
            r#"require "doc-gen4" from copy "../b""#,
        ),
    ];
    for (got, want) in ok {
        assert_eq!(got.unwrap(), want);
    }
    for err in [
        line("batteries", reservoir(Pin::Rev("v1".to_owned())), 9),
        line("b", path(true), 34),
        line("doc-gen4", git(None, None), 9),
        line("b", reservoir(Pin::Version("1.2".to_owned())), 37),
    ] {
        assert!(matches!(err, Err(EditError::Unsupported { .. })), "{err:?}");
    }
}

#[test]
fn a_written_line_is_read_back() {
    let sources = [
        reservoir(Pin::Rev("v4.37.1".to_owned())),
        NewSource::Git {
            url: "https://github.com/a/b".to_owned(),
            rev: Some("v4.37.1".to_owned()),
            sub_dir: Some("sub".to_owned()),
        },
    ];
    for source in sources {
        for name in ["batteries", "doc-gen4", "Foo.b"] {
            let text = format!("{HEAD}{}\n", line(name, source.clone(), 37).unwrap());
            let edited = set(&text, name, "v4.37.1", "v4.38.0").unwrap();
            assert_eq!(edited.text, text.replace("v4.37.1", "v4.38.0"), "{text}");
        }
    }
}
