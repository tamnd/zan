//! What Lake's `translate-config` does not show of a `lakefile.lean`.
//!
//! When zan cannot run the probe (on Windows, for example), Lake's
//! `translate-config` reads each lakefile. Its output has each field of
//! the packages, libraries, executables, input files and input
//! directories, except `nativeFacets` (`genToToml` in
//! `Lake/CLI/Translate/Toml.lean`, the same from v4.32.0 to v4.38.0-rc2).
//! It leaves out `target`, `extern_lib`, facets, scripts and hooks. A
//! `lakefile.toml` can declare none of these (`Lake/Load/Toml.lean`), so
//! for it the output is complete.
//!
//! A facet declaration can change what a module needs. The facets of all
//! lakefiles go into one map of the workspace (`addFacetDecls` in
//! `Lake/Load/Resolve.lean`), and a later entry replaces an earlier one.
//! The `module_facet` command cannot take the name of a built-in facet,
//! but a declaration with the attribute can:
//!
//! ```lean
//! @[«module_facet»] def x : ModuleFacetDecl := {name := `module.olean, config := ...}
//! ```
//!
//! This declaration then changes the `.olean` facet of each module of the
//! workspace. So if a `lakefile.lean` that only `translate-config` read can
//! declare a facet, zan cannot tell anything of the workspace. [`scan`]
//! looks for the words that a declaration needs, outside comments and
//! strings, and for imports that are not part of Lake.
//!
//! Known limit: a lakefile runs code when Lean elaborates it. Code that
//! makes a declaration without these words (with a name that it builds
//! from strings, for example) is hidden from this scan. zan cannot see
//! such code in any mode.

use zan_imports::Part;

/// The words of a declaration that can change the facets: the facet
/// attributes, and the commands that can make new commands or run code
/// that declares one.
const WORDS: [&str; 11] = [
    "module_facet",
    "library_facet",
    "package_facet",
    "macro",
    "macro_rules",
    "syntax",
    "elab",
    "elab_rules",
    "initialize",
    "builtin_initialize",
    "attribute",
];

/// The modules that a lakefile can import with no effect on the facets:
/// those of the toolchain.
const TOOLCHAIN: [&str; 4] = ["Lake", "Lean", "Std", "Init"];

/// Why zan cannot see all that the `lakefile.lean` with the text `text`
/// declares, if it cannot: the first word of [`WORDS`] outside comments
/// and strings, or the first import that is not part of the toolchain.
pub(crate) fn scan(text: &str) -> Option<String> {
    if let Some(word) = first_word(text) {
        return Some(format!("has `{word}`"));
    }
    let header = match zan_imports::parse(text) {
        Ok(header) => header,
        Err(e) => return Some(format!("has imports that zan cannot read ({e})")),
    };
    header
        .imports
        .iter()
        .find(|i| {
            !matches!(i.module.parts().first(), Some(Part::Str(root)) if TOOLCHAIN.contains(&root.as_str()))
        })
        .map(|i| format!("imports `{}`", i.module))
}

/// A part of the text.
enum State {
    /// Code, with the number of open `{`.
    Code(usize),
    /// A string. A `{` in it starts code (an interpolated string).
    Str,
}

/// Whether the character can be in an identifier.
fn is_ident(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '_' | '\'' | '!' | '?')
}

/// The first word of [`WORDS`] in the code of the text: not in a comment,
/// a string or a character literal. A part of a dotted name counts, and
/// so does a name in `«»`.
fn first_word(text: &str) -> Option<&'static str> {
    let chars: Vec<char> = text.chars().collect();
    let mut stack = vec![State::Code(0)];
    let mut i = 0;
    let found = |word: &str| WORDS.iter().copied().find(|w| *w == word);
    while i < chars.len() {
        let c = chars[i];
        let next = chars.get(i + 1).copied();
        let state = stack.last_mut()?;
        match state {
            State::Str => match c {
                '\\' => i += 2,
                '"' => {
                    stack.pop();
                    i += 1;
                }
                '{' => {
                    stack.push(State::Code(0));
                    i += 1;
                }
                _ => i += 1,
            },
            State::Code(depth) => match c {
                '-' if next == Some('-') => {
                    while i < chars.len() && chars[i] != '\n' {
                        i += 1;
                    }
                }
                '/' if next == Some('-') => i = block_comment_end(&chars, i),
                '"' => {
                    stack.push(State::Str);
                    i += 1;
                }
                '{' => {
                    *depth += 1;
                    i += 1;
                }
                '}' => {
                    if *depth == 0 {
                        // The end of the code in an interpolated string.
                        if stack.len() > 1 {
                            stack.pop();
                        }
                    } else {
                        *depth -= 1;
                    }
                    i += 1;
                }
                '\'' => i = char_literal_end(&chars, i),
                '«' => {
                    let start = i + 1;
                    let mut end = start;
                    while end < chars.len() && chars[end] != '»' {
                        end += 1;
                    }
                    let word: String = chars[start..end].iter().collect();
                    if let Some(w) = found(&word) {
                        return Some(w);
                    }
                    i = end + 1;
                }
                c if is_ident(c) => {
                    let start = i;
                    while i < chars.len() && is_ident(chars[i]) {
                        i += 1;
                    }
                    let word: String = chars[start..i].iter().collect();
                    if let Some(w) = found(&word) {
                        return Some(w);
                    }
                    if word == "r" {
                        i = raw_string_end(&chars, i);
                    }
                }
                _ => i += 1,
            },
        }
    }
    None
}

/// The index after the block comment that starts at `start` (`/-`).
/// Block comments nest.
fn block_comment_end(chars: &[char], start: usize) -> usize {
    let mut depth = 0;
    let mut i = start;
    while i < chars.len() {
        match (chars[i], chars.get(i + 1)) {
            ('/', Some('-')) => {
                depth += 1;
                i += 2;
            }
            ('-', Some('/')) => {
                depth -= 1;
                i += 2;
                if depth == 0 {
                    return i;
                }
            }
            _ => i += 1,
        }
    }
    i
}

/// The index after a character literal that starts at `start`, or after
/// the `'` if it does not start one. A `'` after an identifier is part of
/// it, and [`first_word`] reads it there.
fn char_literal_end(chars: &[char], start: usize) -> usize {
    match chars.get(start + 1) {
        Some('\\') => {
            // The escaped character, then the end.
            let mut i = start + 3;
            while i < chars.len() && i < start + 12 && chars[i] != '\'' {
                i += 1;
            }
            if chars.get(i) == Some(&'\'') {
                i + 1
            } else {
                start + 1
            }
        }
        Some(_) if chars.get(start + 2) == Some(&'\'') => start + 3,
        _ => start + 1,
    }
}

/// The index after a raw string `r#"..."#` whose `r` ends before `at`, or
/// `at` if no raw string starts there.
fn raw_string_end(chars: &[char], at: usize) -> usize {
    let mut i = at;
    while chars.get(i) == Some(&'#') {
        i += 1;
    }
    if chars.get(i) != Some(&'"') {
        return at;
    }
    let hashes = i - at;
    i += 1;
    while i < chars.len() {
        if chars[i] == '"' && (1..=hashes).all(|k| chars.get(i + k) == Some(&'#')) {
            return i + 1 + hashes;
        }
        i += 1;
    }
    i
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_lakefile_with_targets_and_comments_hides_nothing() {
        let text = r##"import Lake
open Lake DSL

/-! A lakefile. The words macro and module_facet in a comment do not count.
  /- nested: elab -/ still a comment: syntax -/

-- initialize, attribute
package demo where
  leanOptions := #[⟨`pp.unicode.fun, true⟩]

@[default_target]
lean_lib Demo where
  moreLeanArgs := #["-Dmacro=1", s!"{"elab"} syntax"]
  defaultFacets := #[LeanLib.leanArtsFacet]

def c : Char := '"'
def d : Char := '\''
def elabArts' := r#"macro "quoted" attribute"#
"##;
        assert_eq!(scan(text), None);
    }

    #[test]
    fn a_facet_declaration_hides_what_lake_builds() {
        let text =
            "import Lake\nopen Lake DSL\n\n@[module_facet] def x : ModuleFacetDecl := sorry\n";
        assert_eq!(scan(text).as_deref(), Some("has `module_facet`"));
        for (text, word) in [
            ("library_facet foo : Unit := pure ()", "library_facet"),
            ("@[Lake.package_facet] def y := 1", "package_facet"),
            ("@[«module_facet»] def y := 1", "module_facet"),
            ("macro \"m\" : command => `(def x := 1)", "macro"),
            ("local macro_rules | `(x) => `(y)", "macro_rules"),
            ("syntax \"s\" : command", "syntax"),
            ("elab \"e\" : command => pure ()", "elab"),
            ("initialize pure ()", "initialize"),
            ("attribute [module_facet] x", "attribute"),
            ("attribute [simp] x", "attribute"),
            // Code in an interpolated string is code.
            ("def s := s!\"{ macro }\"", "macro"),
        ] {
            assert_eq!(first_word(text), Some(word), "{text}");
        }
    }

    #[test]
    fn the_checked_proofwidgets_lakefiles_hide_nothing() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../zan-trace/tests/fixtures/proofwidgets");
        for name in ["lakefile-2f0f352.lean", "lakefile-df72b02.lean"] {
            let text = std::fs::read_to_string(dir.join(name)).unwrap_or_else(|e| panic!("{e}"));
            let text = text.as_str();
            let digest = zan_trace::lakefile_digest(text.as_bytes());
            assert!(zan_trace::is_checked_for_facets(&digest));
            assert_eq!(scan(text), None, "{name}");
        }
    }

    #[test]
    fn an_import_outside_the_toolchain_hides_what_lake_builds() {
        let text = "import Lake\nimport Std.Data\nimport Lean.Elab\n\npackage demo\n";
        assert_eq!(scan(text), None);
        let text = "import Lake\nimport Facets.Defs\n\npackage demo\n";
        assert_eq!(scan(text).as_deref(), Some("imports `Facets.Defs`"));
    }
}
