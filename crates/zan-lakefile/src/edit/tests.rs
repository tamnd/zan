use super::*;

fn parse(text: &str, minor: u32) -> Lakefile {
    Lakefile::parse("lakefile.toml", text, LakeVersion::new(minor)).unwrap()
}

fn reservoir(name: &str, pin: Pin) -> NewRequire {
    NewRequire {
        name: name.to_owned(),
        source: NewSource::Reservoir {
            scope: "leanprover-community".to_owned(),
            pin,
        },
    }
}

fn rev(r: &str) -> Pin {
    Pin::Rev(r.to_owned())
}

fn git(name: &str, url: &str, rev: Option<&str>) -> NewRequire {
    NewRequire {
        name: name.to_owned(),
        source: NewSource::Git {
            url: url.to_owned(),
            rev: rev.map(str::to_owned),
            sub_dir: None,
        },
    }
}

/// Add `new` to `text`, check that removing it gives `text` again, and
/// give the text after the add.
fn add(text: &str, minor: u32, new: &NewRequire) -> String {
    let file = parse(text, minor);
    let edited = file.add_require(new).unwrap();
    assert_eq!(edited.change, Change::Added);
    let after = edited.file.to_string();
    let back = edited.file.remove_require(&new.name).unwrap();
    assert_eq!(back.change, Change::Removed);
    assert_eq!(back.file.to_string(), text, "add then remove of {after:?}");
    after
}

fn batteries() -> NewRequire {
    reservoir("batteries", rev("v4.37.0"))
}

const BATTERIES: &str =
    "[[require]]\nname = \"batteries\"\nscope = \"leanprover-community\"\nrev = \"v4.37.0\"\n";

#[test]
fn a_new_entry_goes_after_the_last_require() {
    let text = "name = \"a\"\n\n[[require]]\nname = \"mathlib\"\nscope = \"leanprover-community\"\nrev = \"v4.37.0\"\n\n[[lean_lib]]\nname = \"A\"\n";
    let want = format!(
        "name = \"a\"\n\n[[require]]\nname = \"mathlib\"\nscope = \"leanprover-community\"\nrev = \"v4.37.0\"\n\n{BATTERIES}\n[[lean_lib]]\nname = \"A\"\n"
    );
    assert_eq!(add(text, 37, &batteries()), want);
}

#[test]
fn a_new_entry_goes_before_the_first_target() {
    let text = "name = \"a\"\n\n# The library.\n[[lean_exe]]\nname = \"b\"\n\n[[lean_lib]]\nname = \"A\"\n";
    let want = format!(
        "name = \"a\"\n\n{BATTERIES}\n# The library.\n[[lean_exe]]\nname = \"b\"\n\n[[lean_lib]]\nname = \"A\"\n"
    );
    assert_eq!(add(text, 37, &batteries()), want);
}

#[test]
fn a_new_entry_goes_at_the_end() {
    assert_eq!(
        add("name = \"a\"\n", 37, &batteries()),
        format!("name = \"a\"\n\n{BATTERIES}")
    );
    assert_eq!(
        add("name = \"a\"\n# The end.\n\n\n", 37, &batteries()),
        format!("name = \"a\"\n# The end.\n\n{BATTERIES}\n\n")
    );
    assert_eq!(
        add("name = \"a\"\n\n[x]\ny = 1", 37, &batteries()),
        format!(
            "name = \"a\"\n\n[x]\ny = 1\n\n{}",
            BATTERIES.trim_end_matches('\n')
        )
    );
}

#[test]
fn a_file_with_no_line_break_at_the_end_keeps_none() {
    let text = "name = \"a\"\n\n[[require]]\nname = \"b\"\nscope = \"c\"";
    let after = add(text, 37, &batteries());
    assert_eq!(
        after,
        format!("{text}\n\n{}", BATTERIES.trim_end_matches('\n'))
    );
}

#[test]
fn crlf_stays_crlf() {
    let text = "name = \"a\"\r\n\r\n[[require]]\r\nname = \"b\"\r\nscope = \"c\"\r\n";
    let after = add(text, 37, &batteries());
    assert_eq!(
        after,
        format!("{text}\r\n{}", BATTERIES.replace('\n', "\r\n"))
    );
}

#[test]
fn a_byte_order_mark_stays() {
    let text = "\u{feff}name = \"a\"\n";
    assert_eq!(
        add(text, 37, &batteries()),
        format!("\u{feff}name = \"a\"\n\n{BATTERIES}")
    );
}

#[test]
fn entries_with_no_blank_line_between_get_none() {
    let text = "name = \"a\"\n\n[[require]]\nname = \"b\"\n[[require]]\nname = \"c\"\n";
    assert_eq!(add(text, 37, &batteries()), format!("{text}{BATTERIES}"));
}

#[test]
fn the_keys_get_the_spaces_of_the_last_entry() {
    let text = "name = \"a\"\n\n[[require]]\n  name = \"b\"\n  scope = \"c\" # pinned\n";
    assert_eq!(
        add(text, 37, &git("d", "https://x/d", Some("main"))),
        format!("{text}\n[[require]]\n  name = \"d\"\n  rev = \"main\"\n  git = \"https://x/d\"\n")
    );
}

#[test]
fn dotted_keys_and_comments_stay() {
    let text = "name = \"a\"\nleanOptions.pp.unicode = true\n\n[[require]]\nname = \"b\"\n# The fork.\ngit.url = \"https://x/b\"\ngit.subDir = \"b\"\nrev = \"main\"\n";
    assert_eq!(add(text, 37, &batteries()), format!("{text}\n{BATTERIES}"));
}

#[test]
fn the_inline_form_stays_inline() {
    let new = batteries();
    let inline = "{ name = \"batteries\", scope = \"leanprover-community\", rev = \"v4.37.0\" }";
    assert_eq!(
        add("name = \"a\"\nrequire = [{name = \"b\"}]\n", 37, &new),
        "name = \"a\"\nrequire = [{name = \"b\"}, {name = \"batteries\", scope = \"leanprover-community\", rev = \"v4.37.0\"}]\n"
    );
    assert_eq!(
        add(
            "name = \"a\"\nrequire = [\n  { name = \"b\" },\n]\n",
            37,
            &new
        ),
        format!("name = \"a\"\nrequire = [\n  {{ name = \"b\" }},\n  {inline},\n]\n")
    );
    assert_eq!(
        add("name = \"a\"\nrequire = []\n", 37, &new),
        format!("name = \"a\"\nrequire = [{inline}]\n")
    );
}

#[test]
fn old_lake_gets_a_git_source() {
    let text = "name = \"a\"\n";
    let new = git("b", "https://x/b", Some("v1"));
    for minor in [9, 16, 24, 37] {
        assert_eq!(
            add(text, minor, &new),
            "name = \"a\"\n\n[[require]]\nname = \"b\"\nrev = \"v1\"\ngit = \"https://x/b\"\n"
        );
    }
    let e = parse(text, 9).add_require(&batteries()).unwrap_err();
    assert!(matches!(e, EditError::Unsupported { .. }), "{e}");
    assert_eq!(e.code(), Code::LakefileEdit);
}

#[test]
fn a_path_can_be_copied_from_v4_35() {
    let new = NewRequire {
        name: "b".to_owned(),
        source: NewSource::Path {
            dir: "../b".to_owned(),
            copy: true,
        },
    };
    assert_eq!(
        add("name = \"a\"\n", 37, &new),
        "name = \"a\"\n\n[[require]]\nname = \"b\"\npath = \"../b\"\ncopy = true\n"
    );
    let e = parse("name = \"a\"\n", 34).add_require(&new).unwrap_err();
    assert!(e.to_string().contains("v4.35.0"), "{e}");
}

#[test]
fn a_version_range_must_be_one_that_lake_reads() {
    let new = reservoir("b", Pin::Version("^1.2".to_owned()));
    for minor in [16, 37] {
        assert_eq!(
            add("name = \"a\"\n", minor, &new),
            "name = \"a\"\n\n[[require]]\nname = \"b\"\nscope = \"leanprover-community\"\nversion = \"^1.2\"\n"
        );
    }
    let bare = reservoir("b", Pin::Version("1.2.0".to_owned()));
    let e = parse("name = \"a\"\n", 37).add_require(&bare).unwrap_err();
    assert!(e.to_string().contains("bare versions"), "{e}");
    assert!(parse("name = \"a\"\n", 24).add_require(&bare).is_ok());
}

#[test]
fn adding_a_required_package_changes_its_rev() {
    let text = "name = \"a\"\n\n[[require]]\nname = \"batteries\"\nscope = \"leanprover-community\"\nrev = \"v4.36.0\" # pinned\n";
    let edited = parse(text, 37).add_require(&batteries()).unwrap();
    assert_eq!(edited.file.to_string(), text.replace("v4.36.0", "v4.37.0"));
    let Change::Updated(changes) = &edited.change else {
        panic!("{:?}", edited.change)
    };
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0].to_string(), "rev \"v4.36.0\" → \"v4.37.0\"");
    let again = edited.file.add_require(&batteries()).unwrap();
    assert_eq!(again.change, Change::Unchanged);
    assert_eq!(again.file.to_string(), edited.file.to_string());
}

#[test]
fn single_quotes_stay() {
    let text = "name = \"a\"\n\n[[require]]\nname = 'b'\nscope = 'c'\nrev = 'v1'\n";
    let edited = parse(text, 37).set_require_rev("b", "v2").unwrap();
    assert_eq!(edited.file.to_string(), text.replace("v1", "v2"));
}

#[test]
fn a_version_replaces_a_rev() {
    let text = "name = \"a\"\n\n[[require]]\nname = \"b\"\nscope = \"c\"\nrev = \"v1\"\noptions = {x = \"1\"}\n";
    let edited = parse(text, 37).set_require_version("b", "^2.0").unwrap();
    assert_eq!(
        edited.file.to_string(),
        "name = \"a\"\n\n[[require]]\nname = \"b\"\nscope = \"c\"\nversion = \"^2.0\"\noptions = {x = \"1\"}\n"
    );
    let back = edited.file.set_require_rev("b", "v1").unwrap();
    assert_eq!(back.file.to_string(), text);
}

#[test]
fn a_git_table_gets_the_rev_that_lake_reads() {
    let text =
        "name = \"a\"\n\n[[require]]\nname = \"b\"\ngit = {url = \"https://x/b\", rev = \"v1\"}\n";
    // Lake v4.9.0 reads the rev in the table, so the table becomes a URL.
    let old = parse(text, 9).set_require_rev("b", "v2").unwrap();
    assert_eq!(
        old.file.to_string(),
        "name = \"a\"\n\n[[require]]\nname = \"b\"\nrev = \"v2\"\ngit = \"https://x/b\"\n"
    );
    // Later releases read only the outer rev.
    let new = parse(text, 37).set_require_rev("b", "v2").unwrap();
    assert_eq!(
        new.file.to_string(),
        "name = \"a\"\n\n[[require]]\nname = \"b\"\nrev = \"v2\"\ngit = {url = \"https://x/b\", rev = \"v1\"}\n"
    );
}

#[test]
fn a_dotted_git_key_can_change() {
    let text = "name = \"a\"\n\n[[require]]\nname = \"b\"\ngit.url = \"https://x/b\"\ngit.subDir = \"b\"\nrev = \"v1\"\n";
    let edited = parse(text, 37).set_require_rev("b", "v2").unwrap();
    assert_eq!(edited.file.to_string(), text.replace("v1", "v2"));
    let moved = parse(text, 37)
        .update_require(&git("b", "https://y/b", Some("v1")))
        .unwrap();
    assert_eq!(
        moved.file.to_string(),
        "name = \"a\"\n\n[[require]]\nname = \"b\"\ngit = \"https://y/b\"\nrev = \"v1\"\n"
    );
}

#[test]
fn a_source_can_change() {
    let text = "name = \"a\"\n\n[[require]]\nname = \"b\"\nscope = \"c\"\nrev = \"v1\"\n";
    let edited = parse(text, 37)
        .update_require(&git("b", "https://x/b", Some("main")))
        .unwrap();
    assert_eq!(
        edited.file.to_string(),
        "name = \"a\"\n\n[[require]]\nname = \"b\"\nscope = \"c\"\nrev = \"main\"\ngit = \"https://x/b\"\n"
    );
    let back = edited
        .file
        .update_require(&NewRequire {
            name: "b".to_owned(),
            source: NewSource::Reservoir {
                scope: "c".to_owned(),
                pin: rev("v1"),
            },
        })
        .unwrap();
    assert_eq!(back.file.to_string(), text);
}

#[test]
fn an_inline_entry_can_change() {
    let text =
        "name = \"a\"\nrequire = [{name = \"b\", scope = \"c\", rev = \"v1\"}, {name = \"d\"}]\n";
    let edited = parse(text, 37).set_require_version("b", "^1").unwrap();
    assert_eq!(
        edited.file.to_string(),
        "name = \"a\"\nrequire = [{name = \"b\", scope = \"c\", version = \"^1\"}, {name = \"d\"}]\n"
    );
    let removed = edited.file.remove_require("b").unwrap();
    assert_eq!(
        removed.file.to_string(),
        "name = \"a\"\nrequire = [{name = \"d\"}]\n"
    );
    let removed = removed.file.remove_require("d").unwrap();
    assert_eq!(removed.file.to_string(), "name = \"a\"\nrequire = []\n");
}

#[test]
fn remove_takes_the_comments_directly_above() {
    let text = "name = \"a\"\n\n# Kept.\n\n# Removed.\n[[require]]\nname = \"b\"\n\n[[require]]\nname = \"c\"\n";
    let edited = parse(text, 37).remove_require("b").unwrap();
    assert_eq!(
        edited.file.to_string(),
        "name = \"a\"\n\n# Kept.\n\n[[require]]\nname = \"c\"\n"
    );
    let edited = parse(text, 37).remove_require("c").unwrap();
    assert_eq!(
        edited.file.to_string(),
        "name = \"a\"\n\n# Kept.\n\n# Removed.\n[[require]]\nname = \"b\"\n"
    );
}

#[test]
fn comments_directly_below_an_entry_stay_with_it() {
    // The comment belongs to `b`: a blank line follows it.
    let text = "name = \"a\"\n\n[[require]]\nname = \"b\"\npath = \"b\"\n# rev = \"main\"\n\n[[lean_lib]]\nname = \"A\"\n";
    let want = "name = \"a\"\n\n[[require]]\nname = \"b\"\npath = \"b\"\n# rev = \"main\"\n\n[[require]]\nname = \"batteries\"\nscope = \"leanprover-community\"\nrev = \"v4.37.0\"\n\n[[lean_lib]]\nname = \"A\"\n";
    assert_eq!(add(text, 37, &batteries()), want);
    let edited = parse(text, 37).remove_require("b").unwrap();
    assert_eq!(
        edited.file.to_string(),
        "name = \"a\"\n\n[[lean_lib]]\nname = \"A\"\n"
    );

    // At the end of the file, and with no blank line between entries: the
    // new entry gets a blank line after the comment.
    let text = "name = \"a\"\n[[require]]\nname = \"b\"\npath = \"b\"\n[[require]]\nname = \"c\"\npath = \"c\"\n# rev = \"main\"";
    let after = add(text, 37, &batteries());
    assert_eq!(after, format!("{text}\n\n{}", BATTERIES.trim_end()));
    let edited = parse(text, 37).remove_require("c").unwrap();
    assert_eq!(
        edited.file.to_string(),
        "name = \"a\"\n[[require]]\nname = \"b\"\npath = \"b\""
    );

    // A header follows directly: the comment belongs to the header.
    let text = "name = \"a\"\n\n[[require]]\nname = \"b\"\npath = \"b\"\n# The library.\n[[lean_lib]]\nname = \"A\"\n";
    let edited = parse(text, 37).remove_require("b").unwrap();
    assert_eq!(
        edited.file.to_string(),
        "name = \"a\"\n# The library.\n[[lean_lib]]\nname = \"A\"\n"
    );
}

#[test]
fn edits_that_zan_does_not_make() {
    let text = "name = \"a\"\n\n[[require]]\nname = \"b\"\n[require.options]\nx = \"1\"\n";
    let e = parse(text, 37).remove_require("b").unwrap_err();
    assert_eq!(
        e.to_string(),
        "zan cannot edit the [[require]] entries of lakefile.toml: line 5: a [[require]] entry has a table header of its own, such as [require.options]"
    );
    let e = parse(text, 37).remove_require("x").unwrap_err();
    assert_eq!(e.code(), Code::UnknownPackage);
    let two = "name = \"a\"\n\n[[require]]\nname = \"b\"\n\n[[require]]\nname = \"b\"\n";
    let e = parse(two, 37).remove_require("b").unwrap_err();
    assert_eq!(
        e,
        EditError::Duplicate {
            name: "b".to_owned(),
            count: 2
        }
    );
    let e = parse(
        "name = \"a\"\n\n[[require]]\nname = \"b\"\npath = \"b\"\n",
        37,
    )
    .set_require_rev("b", "v1")
    .unwrap_err();
    assert!(matches!(e, EditError::Unsupported { .. }));
    assert_eq!(e.to_diagnostic().code(), Code::LakefileEdit);
}

#[test]
fn add_then_remove_gives_the_same_bytes() {
    let texts = [
        "name = \"a\"",
        "name = \"a\"\n\n\n",
        "\u{feff}name = \"a\"\r\n",
        "name = \"a\"\n[[lean_lib]]\nname = \"A\"",
        "name = \"a\"\n\n[[require]]\nname = \"b\"\ngit = \"https://x/b\"\n# A note.\n\n[[lean_exe]]\nname = \"c\"\n",
        "name = \"a\"\nrequire = [ ]\n",
        "name = \"a\"\nrequire = [{name = \"b\", path = \"b\"},\n  {name = \"c\", path = \"c\"} # c\n]\n",
        "# Top.\nname = \"a\" # The name.\n[[require]]\nname = \"b\"\npath = \"b\"\n[[require]]\nname = \"c\"\npath = \"c\"",
    ];
    let news = [
        git("z", "https://x/z", None),
        NewRequire {
            name: "z".to_owned(),
            source: NewSource::Path {
                dir: "z\\\"q".to_owned(),
                copy: false,
            },
        },
    ];
    for text in texts {
        for minor in [9, 16, 24, 37] {
            for new in &news {
                add(text, minor, new);
            }
        }
    }
}

#[test]
fn require_lines_of_tables_and_inline_tables() {
    let text = "name = \"a\"\r\n\r\n# tactics\r\n[[require]]\r\nname = \"b\"\r\n\r\n[[require]]\r\nname = \"c\"";
    assert_eq!(parse(text, 37).require_lines(), Some(vec![4, 7]));
    let text = "name = \"a\"\nrequire = [\n  {name = \"b\"},\n  {name = \"c\"}]\n";
    assert_eq!(parse(text, 37).require_lines(), Some(vec![3, 4]));
    assert_eq!(parse("name = \"a\"\n", 37).require_lines(), Some(vec![]));
}
