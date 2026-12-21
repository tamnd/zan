//! The character classes of Lean identifiers.
//!
//! This file is a translation of `Init/Meta/Defs.lean` and
//! `Init/Data/Char/Basic.lean` from Lean 4 (Copyright (c) Microsoft
//! Corporation, Apache-2.0). The tables must stay equal to the tables of
//! Lean, because a module name that Lean accepts must also parse here.

/// `Char.isWhitespace`: a space, a tab, a carriage return or a line feed.
pub(crate) fn is_whitespace(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\r' | '\n')
}

/// `Char.isAlpha`: an ASCII letter.
fn is_alpha(c: char) -> bool {
    c.is_ascii_alphabetic()
}

/// `Char.isAlphanum`: an ASCII letter or an ASCII digit.
pub(crate) fn is_alphanum(c: char) -> bool {
    c.is_ascii_alphanumeric()
}

/// `isLetterLike`: the Greek, Coptic, letter-like and Latin ranges that Lean
/// allows in identifiers.
pub(crate) fn is_letter_like(c: char) -> bool {
    let v = u32::from(c);
    (0x3b1..=0x3c9).contains(&v) && v != 0x3bb
        || (0x391..=0x3a9).contains(&v) && v != 0x3a0 && v != 0x3a3
        || (0x3ca..=0x3fb).contains(&v)
        || (0x1f00..=0x1ffe).contains(&v)
        || (0x2100..=0x214f).contains(&v)
        || (0x1d49c..=0x1d59f).contains(&v)
        || (0x00c0..=0x00ff).contains(&v) && v != 0x00d7 && v != 0x00f7
        || (0x0100..=0x017f).contains(&v)
}

/// `isSubScriptAlnum`: the subscript digits and letters.
pub(crate) fn is_sub_script_alnum(c: char) -> bool {
    let v = u32::from(c);
    (0x2080..=0x2089).contains(&v)
        || (0x2090..=0x209c).contains(&v)
        || (0x1d62..=0x1d6a).contains(&v)
        || v == 0x2c7c
}

/// `isIdFirst`: a character that can start an identifier.
pub(crate) fn is_id_first(c: char) -> bool {
    is_alpha(c) || c == '_' || is_letter_like(c)
}

/// `isIdRest`: a character that can continue an identifier.
pub(crate) fn is_id_rest(c: char) -> bool {
    is_alphanum(c)
        || matches!(c, '_' | '\'' | '!' | '?')
        || is_letter_like(c)
        || is_sub_script_alnum(c)
}

/// The start of an escaped identifier part.
pub(crate) const ID_BEGIN_ESCAPE: char = '«';

/// The end of an escaped identifier part.
pub(crate) const ID_END_ESCAPE: char = '»';

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn letters_like_lean() {
        assert!(is_id_first('α'));
        assert!(!is_id_first('λ'));
        assert!(!is_id_first('Π'));
        assert!(!is_id_first('Σ'));
        assert!(is_id_first('ℕ'));
        assert!(is_id_first('é'));
        assert!(!is_id_first('×'));
        assert!(!is_id_first('1'));
        assert!(is_id_rest('1'));
        assert!(is_id_rest('₁'));
        assert!(!is_id_first('₁'));
        assert!(is_id_rest('?'));
        assert!(!is_id_rest('.'));
        assert!(!is_id_rest('-'));
    }
}
