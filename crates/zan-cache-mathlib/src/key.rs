//! The parts of the cache key that zan reads from the Mathlib checkout.
//!
//! `lake exe cache` names each `.ltar` file by a hash. The code of that
//! hash is in `Cache/Hashing.lean`, `Cache/IO.lean` and `Cache/Lean.lean`
//! of Mathlib, and some of its values change between Mathlib versions:
//! Mathlib v4.32.x and older use `rootHashGeneration := 4`, v4.33.0 and
//! later use 5. So zan reads these values from the files of the checkout,
//! at the commit that is checked out, and never from a table of versions.
//!
//! zan reads two values:
//! - `rootHashGeneration` in `Cache/IO.lean`, the first number of the
//!   root hash.
//! - The roots of `isPartOfMathlibCache` in `Cache/IO.lean`: only a module
//!   with one of these roots has a hash, and only its imports with these
//!   roots go into its hash.
//!
//! zan also checks that the rest of the hash code is the code that zan
//! copies (see [`ANCHORS`]). If a value is missing, is there twice or is
//! not a plain value, or if the code is different, zan does not guess:
//! [`Key::read`] gives [`Error::CacheKey`], and the caller runs Mathlib's
//! own `lake exe cache get`.

use std::fs;
use std::path::Path;

use zan_imports::{Name, Part};

use crate::error::Error;

/// The file with `rootHashGeneration` and `isPartOfMathlibCache`,
/// relative to the Mathlib package.
pub const IO_FILE: &str = "Cache/IO.lean";

/// The file with the root hash and the file hash.
pub const HASHING_FILE: &str = "Cache/Hashing.lean";

/// The file with the name of an `.ltar` file.
pub const LEAN_FILE: &str = "Cache/Lean.lean";

/// The files of the key, relative to the Mathlib package.
pub const FILES: [&str; 3] = [IO_FILE, HASHING_FILE, LEAN_FILE];

/// Code that each file must have, with all white space removed and with no
/// comments. Each piece is code that [`crate::hash`] copies. Mathlib
/// v4.30.0 to v4.38.0-rc2 have each of them.
pub const ANCHORS: [(&str, &str); 7] = [
    // `content_hash`.
    (
        HASHING_FILE,
        "defhashFileContents(contents:String):UInt64:=hashcontents.crlfToLf",
    ),
    // `root_hash`: the three files, in this order, after the generation.
    (
        HASHING_FILE,
        "letrootFiles:ListFilePath:=[mathlibDepPath/\"lakefile.lean\",\
         mathlibDepPath/\"lean-toolchain\",mathlibDepPath/\"lake-manifest.json\"]\
         lethashes←rootFiles.mapMfunpath=>hashFileContents<$>IO.FS.readFilepath\
         returnhash(rootHashGeneration::hashes)",
    ),
    // `path_hash`.
    (
        HASHING_FILE,
        "letfilePath:=mkFilePath(mod.components.maptoString)|>.withExtension\"lean\"",
    ),
    (HASHING_FILE, "letpathHash:=hashfilePath.components"),
    // `file_hash`.
    (
        HASHING_FILE,
        "::pathHash::hashFileContentscontent::importHashes.toList",
    ),
    // `ltar_name`: 8 bytes as 16 hex digits.
    (
        LEAN_FILE,
        "defUInt64.asLTar(n:UInt64):String:=s!\"{Nat.toHexDigitsn.toNat8}.ltar\"",
    ),
    // The predicate that [`Key::roots`] comes from is the one that the
    // hashes use.
    (HASHING_FILE, "isPartOfMathlibCache"),
];

/// The values of the cache key that differ between Mathlib versions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Key {
    /// `rootHashGeneration`.
    pub generation: u64,
    /// The roots of `isPartOfMathlibCache`, in the order of the file.
    pub roots: Vec<String>,
}

impl Key {
    /// Read the key from the Mathlib package in `mathlib`.
    pub fn read(mathlib: &Path) -> Result<Key, Error> {
        let mut texts = Vec::with_capacity(FILES.len());
        for name in FILES {
            let path = mathlib.join(name);
            let text = match fs::read(&path) {
                Ok(bytes) => String::from_utf8(bytes).map_err(|_| Error::CacheKey {
                    why: format!("`{name}` of Mathlib is not UTF-8"),
                })?,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    return Err(Error::CacheKey {
                        why: format!("Mathlib has no `{name}`"),
                    });
                }
                Err(e) => return Err(Error::io("read", &path, e)),
            };
            texts.push(text);
        }
        Key::parse(&texts[0], &texts[1], &texts[2]).map_err(|why| Error::CacheKey { why })
    }

    /// Read the key from the texts of `Cache/IO.lean`, `Cache/Hashing.lean`
    /// and `Cache/Lean.lean`. The error says what zan did not find.
    pub fn parse(io: &str, hashing: &str, lean: &str) -> Result<Key, String> {
        // A definition in a string is not a definition. The anchors have
        // strings in them, so these two files keep their strings.
        let io = strip(io, false);
        let hashing = strip(hashing, true);
        let lean = strip(lean, true);
        for (file, anchor) in ANCHORS {
            let text = if file == LEAN_FILE { &lean } else { &hashing };
            if !squeeze(text).contains(anchor) {
                return Err(format!(
                    "the hash code in `{file}` of Mathlib is not the code that zan knows"
                ));
            }
        }
        let generation = generation(&io)?;
        let roots = roots(&io)?;
        Ok(Key { generation, roots })
    }

    /// The module has a root of [`Key::roots`], so it can have a hash.
    pub fn covers(&self, module: &Name) -> bool {
        matches!(module.parts().first(), Some(Part::Str(root)) if self.roots.iter().any(|r| r == root))
    }
}

/// The value of `def rootHashGeneration : UInt64 := N`.
fn generation(io: &str) -> Result<u64, String> {
    let body = definition(io, "rootHashGeneration")?;
    let missing =
        || format!("`rootHashGeneration` in `{IO_FILE}` of Mathlib is not `: UInt64 := <number>`");
    let rest = squeeze(body);
    let value = rest.strip_prefix(":UInt64:=").ok_or_else(missing)?;
    if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
        return Err(missing());
    }
    value.parse::<u64>().map_err(|_| missing())
}

/// The roots of ``def isPartOfMathlibCache (mod : Name) : Bool := #[`A,
/// `B].contains mod.getRoot``.
fn roots(io: &str) -> Result<Vec<String>, String> {
    let body = definition(io, "isPartOfMathlibCache")?;
    let missing = || {
        format!(
            "`isPartOfMathlibCache` in `{IO_FILE}` of Mathlib is not a list of roots that zan can read"
        )
    };
    let rest = squeeze(body);
    let list = rest
        .strip_prefix("(mod:Name):Bool:=#[")
        .and_then(|rest| rest.strip_suffix("].containsmod.getRoot"))
        .ok_or_else(missing)?;
    let mut roots = Vec::new();
    for item in list.split(',') {
        let name = item.strip_prefix('`').ok_or_else(missing)?;
        let mut chars = name.chars();
        let first = chars.next().ok_or_else(missing)?;
        if !(first.is_alphabetic() || first == '_')
            || !chars.all(|c| c.is_alphanumeric() || c == '_' || c == '\'')
        {
            return Err(missing());
        }
        if roots.iter().any(|r| r == name) {
            return Err(missing());
        }
        roots.push(name.to_owned());
    }
    Ok(roots)
}

/// The text after `def <name>` up to the next line that starts with a
/// character other than white space, or up to the end. There must be
/// exactly one such `def`.
fn definition<'t>(text: &'t str, name: &str) -> Result<&'t str, String> {
    let mut found = Vec::new();
    let mut from = 0;
    while let Some(i) = text[from..].find(name) {
        let start = from + i;
        let end = start + name.len();
        from = end;
        let before = text[..start].trim_end_matches([' ', '\t', '\n', '\r']);
        let is_def = before.ends_with("def")
            && before.len() < start
            && !before[..before.len() - 3]
                .chars()
                .next_back()
                .is_some_and(is_ident_char);
        let whole = !text[end..].chars().next().is_some_and(is_ident_char);
        if is_def && whole {
            found.push(end);
        }
    }
    match found.as_slice() {
        [] => Err(format!("`{IO_FILE}` of Mathlib has no `def {name}`")),
        [end] => {
            let rest = &text[*end..];
            let stop = rest
                .match_indices('\n')
                .map(|(i, _)| i + 1)
                .find(|&i| rest[i..].starts_with(|c: char| !c.is_whitespace()))
                .unwrap_or(rest.len());
            Ok(&rest[..stop])
        }
        _ => Err(format!(
            "`{IO_FILE}` of Mathlib has `def {name}` more than once"
        )),
    }
}

/// A character of a Lean identifier.
fn is_ident_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '\'' || c == '.' || c == '!' || c == '?'
}

/// The text with no white space.
fn squeeze(text: &str) -> String {
    text.chars().filter(|c| !c.is_whitespace()).collect()
}

/// The Lean text with each comment replaced by spaces, so that each line
/// keeps its place. `--` comments go to the end of the line, and `/- -/`
/// comments nest. A comment mark in a string or a character literal is not
/// a comment. Without `strings`, the text in each string is spaces too.
fn strip(text: &str, strings: bool) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let blank = |out: &mut String, c: char| out.push(if c == '\n' { '\n' } else { ' ' });
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        let next = chars.get(i + 1).copied();
        if c == '-' && next == Some('-') {
            while i < chars.len() && chars[i] != '\n' {
                out.push(' ');
                i += 1;
            }
        } else if c == '/' && next == Some('-') {
            let mut depth = 0usize;
            while i < chars.len() {
                let pair = (chars[i], chars.get(i + 1).copied());
                if pair == ('/', Some('-')) {
                    depth += 1;
                    out.push_str("  ");
                    i += 2;
                } else if pair == ('-', Some('/')) {
                    depth -= 1;
                    out.push_str("  ");
                    i += 2;
                    if depth == 0 {
                        break;
                    }
                } else {
                    blank(&mut out, chars[i]);
                    i += 1;
                }
            }
        } else if c == '"' {
            out.push(c);
            i += 1;
            while i < chars.len() {
                let end = chars[i] == '"';
                let len = if chars[i] == '\\' && i + 1 < chars.len() {
                    2
                } else {
                    1
                };
                for &c in &chars[i..i + len] {
                    if strings || end {
                        out.push(c);
                    } else {
                        blank(&mut out, c);
                    }
                }
                i += len;
                if end {
                    break;
                }
            }
        } else if c == '\''
            && !out.chars().next_back().is_some_and(is_ident_char)
            && let Some(len) = char_literal(&chars[i..])
        {
            out.extend(&chars[i..i + len]);
            i += len;
        } else {
            out.push(c);
            i += 1;
        }
    }
    out
}

/// The length of the character literal at the start of `chars`, such as
/// `'a'` or `'\n'`, if there is one.
fn char_literal(chars: &[char]) -> Option<usize> {
    match chars {
        ['\'', '\\', _, '\'', ..] => Some(4),
        ['\'', '\\', ..] => {
            let end = chars.iter().skip(2).position(|&c| c == '\'' || c == '\n')? + 2;
            (chars[end] == '\'').then_some(end + 1)
        }
        ['\'', c, '\'', ..] if *c != '\n' => Some(3),
        _ => None,
    }
}

/// Cache files with the hash code that zan knows, for the tests of zan.
#[doc(hidden)]
pub mod sample {
    use std::fmt::Write as _;
    use std::fs;
    use std::path::Path;

    use super::{HASHING_FILE, IO_FILE, LEAN_FILE};
    use crate::hash::CACHE_ROOTS;

    /// The parts of `Cache/Hashing.lean` that zan reads.
    pub const HASHING: &str = r#"
def hashFileContents (contents : String) : UInt64 :=
  -- revert potential file transformation by git's `autocrlf`
  hash contents.crlfToLf

def getRootHash : CacheM UInt64 := do
  let mathlibDepPath := (← read).mathlibDepPath
  let rootFiles : List FilePath := [
    mathlibDepPath / "lakefile.lean",
    mathlibDepPath / "lean-toolchain",
    mathlibDepPath / "lake-manifest.json"]
  let hashes ← rootFiles.mapM fun path =>
    hashFileContents <$> IO.FS.readFile path
  return hash (rootHashGeneration :: hashes)

partial def getHash (mod : Name) : HashM <| Option UInt64 := do
  let inCache := isPartOfMathlibCache mod
  let filePath := mkFilePath (mod.components.map toString) |>.withExtension "lean"
  let pathHash := hash filePath.components -- TODO: change to `hash mod`
  let fileHash :=
    hash <| (← get).rootHash :: pathHash :: hashFileContents content :: importHashes.toList
"#;

    /// The parts of `Cache/Lean.lean` that zan reads.
    pub const LEAN: &str = r#"
def UInt64.asLTar (n : UInt64) : String :=
  s!"{Nat.toHexDigits n.toNat 8}.ltar"
"#;

    /// A `Cache/IO.lean` with `rootHashGeneration := generation`, and with
    /// the roots of [`CACHE_ROOTS`].
    pub fn io(generation: u64) -> String {
        let mut text = String::from("def isPartOfMathlibCache (mod : Name) : Bool := #[");
        for (i, root) in CACHE_ROOTS.iter().enumerate() {
            let comma = if i == 0 { "" } else { "," };
            let _ = write!(text, "{comma}\n  `{root}");
        }
        let _ = write!(
            text,
            "].contains mod.getRoot\n\ndef rootHashGeneration : UInt64 := {generation}\n"
        );
        text
    }

    /// Write the three files into the Mathlib package `mathlib`.
    pub fn write(mathlib: &Path, generation: u64) -> std::io::Result<()> {
        fs::create_dir_all(mathlib.join("Cache"))?;
        fs::write(mathlib.join(IO_FILE), io(generation))?;
        fs::write(mathlib.join(HASHING_FILE), HASHING)?;
        fs::write(mathlib.join(LEAN_FILE), LEAN)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use super::sample::{HASHING, LEAN};

    fn io(generation: &str) -> String {
        format!(
            "/-- Determine if the package `mod` is part of the mathlib cache. -/
def isPartOfMathlibCache (mod : Name) : Bool := #[
  `Mathlib,
  `Batteries,
  -- Allow PRs to upload oleans for Reap for testing.
  `Reap].contains mod.getRoot

/-- Target directory for caching -/
initialize CACHEDIR : FilePath ← pure \".cache\"

/--
NOTE: making changes to `def rootHashGeneration` in a comment does not count.
-/
{generation}

/-- The next definition. -/
def other : Nat := 1
"
        )
    }

    fn parse(io: &str) -> Result<Key, String> {
        Key::parse(io, HASHING, LEAN)
    }

    #[test]
    fn reads_the_generation_and_the_roots() {
        let key = parse(&io("def rootHashGeneration : UInt64 := 4")).unwrap();
        assert_eq!(key.generation, 4);
        assert_eq!(key.roots, ["Mathlib", "Batteries", "Reap"]);
        assert!(key.covers(&Name::from_strs(["Mathlib", "Init"])));
        assert!(!key.covers(&Name::from_strs(["Aesop"])));
    }

    #[test]
    fn the_sample_has_the_roots_of_the_gate() {
        let key = Key::parse(&sample::io(6), HASHING, LEAN).unwrap();
        assert_eq!(key.generation, 6);
        assert_eq!(key.roots, crate::hash::CACHE_ROOTS);
    }

    #[test]
    fn any_spacing_and_comments_are_fine() {
        let io = io("def  rootHashGeneration\n  :  UInt64\n  :=\n  -- the next one\n  6 /- six -/");
        assert_eq!(parse(&io).unwrap().generation, 6);
        let io = io.replace("def  rootHashGeneration", "private def rootHashGeneration");
        assert_eq!(parse(&io).unwrap().generation, 6);
    }

    #[test]
    fn a_missing_or_double_or_odd_generation_is_an_error() {
        let none = parse(&io("")).unwrap_err();
        assert!(none.contains("has no `def rootHashGeneration`"), "{none}");
        let twice =
            io("def rootHashGeneration : UInt64 := 5\ndef rootHashGeneration : UInt64 := 5");
        assert!(parse(&twice).unwrap_err().contains("more than once"));
        for odd in [
            "def rootHashGeneration : UInt64 := 4 + 1",
            "def rootHashGeneration : UInt64 := 0x5",
            "def rootHashGeneration : Nat := 5",
            "def rootHashGeneration : UInt64 := gen",
            "def rootHashGeneration : UInt64 := 99999999999999999999",
            "def rootHashGeneration : UInt64 :=",
        ] {
            let error = parse(&io(odd)).unwrap_err();
            assert!(
                error.contains("is not `: UInt64 := <number>`"),
                "{odd}: {error}"
            );
        }
    }

    #[test]
    fn a_comment_or_a_string_is_not_a_definition() {
        let io = io("-- def rootHashGeneration : UInt64 := 7\n\
             def s : String := \"def rootHashGeneration : UInt64 := 8\"\n\
             def rootHashGeneration : UInt64 := 5");
        assert_eq!(parse(&io).unwrap().generation, 5);
    }

    #[test]
    fn other_hash_code_is_an_error() {
        let io = io("def rootHashGeneration : UInt64 := 5");
        let changed = HASHING.replace("hash filePath.components", "hash mod");
        let error = Key::parse(&io, &changed, LEAN).unwrap_err();
        assert!(error.contains("`Cache/Hashing.lean`"), "{error}");
        let extra = HASHING.replace(
            "mathlibDepPath / \"lake-manifest.json\"]",
            "mathlibDepPath / \"lake-manifest.json\", mathlibDepPath / \"x\"]",
        );
        assert!(Key::parse(&io, &extra, LEAN).is_err());
        let wide = LEAN.replace("n.toNat 8", "n.toNat 16");
        assert!(
            Key::parse(&io, HASHING, &wide)
                .unwrap_err()
                .contains("`Cache/Lean.lean`")
        );
    }

    #[test]
    fn roots_that_zan_cannot_read_are_an_error() {
        let io = io("def rootHashGeneration : UInt64 := 5");
        let odd = io.replace("`Reap]", "`Reap] ++ more");
        assert!(parse(&odd).unwrap_err().contains("isPartOfMathlibCache"));
        let name = io.replace("`Reap]", "`Re.ap]");
        assert!(parse(&name).is_err());
    }

    #[test]
    fn comments_nest_and_keep_lines() {
        let text = "a /- b /- c -/ d -/ e\n-- f\n'-' \"--\" g";
        let stripped = strip(text, true);
        assert_eq!(squeeze(&stripped), "ae'-'\"--\"g");
        assert_eq!(stripped.lines().count(), text.lines().count());
        assert_eq!(squeeze(&strip(text, false)), "ae'-'\"\"g");
    }
}
