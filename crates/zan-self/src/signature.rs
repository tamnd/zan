//! The signature of a release.
//!
//! The release workflow signs `sha256.sum` with the release key of zan, in
//! the format of [minisign](https://jedisct1.github.io/minisign/). The public
//! key is in this crate, so a server that gives a changed archive with a
//! changed checksum file cannot make zan install it. The signature also
//! names the version, so an old release cannot stand in for a new one.

use minisign_verify::{Error, PublicKey, Signature};

use crate::Version;

/// The public key of the releases of zan, as minisign writes it.
pub const RELEASE_KEY: &str = include_str!("../release.pub");

/// The name of the signature of `sha256.sum`.
pub const SIGNATURE: &str = "sha256.sum.minisig";

/// The last release without a signature.
const LAST_UNSIGNED: [u64; 3] = [0, 5, 0];

/// Tell if the release `version` must have a signature. All releases after
/// zan 0.5.0 have one.
pub fn is_signed(version: &Version) -> bool {
    version.numbers > LAST_UNSIGNED
}

/// The comment in the signature of the release `version`. The signature
/// covers it.
pub(crate) fn comment(version: &Version) -> String {
    format!("zan {version}")
}

/// Check that `signature` is the signature of `sums`, the checksum file of
/// the release `version`, with the public key `key`. The error tells what
/// is wrong.
pub(crate) fn verify(
    key: &str,
    version: &Version,
    sums: &[u8],
    signature: &[u8],
) -> Result<(), String> {
    let key = parse_key(key).ok_or("the public key is not a key of minisign")?;
    let signature = std::str::from_utf8(signature)
        .ok()
        .and_then(|text| Signature::decode(text).ok())
        .ok_or("it is not a signature of minisign")?;
    key.verify(sums, &signature, false).map_err(|e| match e {
        Error::UnexpectedKeyId => "it is from a different key",
        _ => "it is not the signature of this checksum file",
    })?;
    let (wanted, found) = (comment(version), signature.trusted_comment());
    if found != wanted {
        let found: String = found.chars().take(80).collect();
        return Err(format!("it is for `{found}`, not for `{wanted}`"));
    }
    Ok(())
}

/// Read a public key: the file that minisign writes, or only its last line.
fn parse_key(text: &str) -> Option<PublicKey> {
    let line = text.lines().rev().find(|line| !line.trim().is_empty())?;
    PublicKey::from_base64(line.trim()).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A text and its signature with the release key of zan. The comment is
    /// not the name of a version, so it is not the signature of a release.
    const TEXT: &[u8] = b"a test of the release key of zan\n";
    const TEXT_SIGNATURE: &str = include_str!("../release-test.minisig");

    #[test]
    fn the_release_key_reads_its_signatures() {
        let version = "1.0.0".parse().unwrap();
        let verify = |text: &[u8], signature: &str| {
            verify(RELEASE_KEY, &version, text, signature.as_bytes()).unwrap_err()
        };
        // Only the comment is wrong, so the key and the signature are good.
        assert_eq!(
            verify(TEXT, TEXT_SIGNATURE),
            "it is for `a test`, not for `zan 1.0.0`"
        );
        assert_eq!(
            verify(b"another text\n", TEXT_SIGNATURE),
            "it is not the signature of this checksum file"
        );
        let forged = TEXT_SIGNATURE.replace(": a test", ": zan 1.0.0");
        assert_ne!(forged, TEXT_SIGNATURE);
        assert_eq!(
            verify(TEXT, &forged),
            "it is not the signature of this checksum file"
        );
        assert_eq!(verify(TEXT, "x"), "it is not a signature of minisign");
        assert_eq!(verify(TEXT, ""), "it is not a signature of minisign");
    }

    #[test]
    fn a_key_is_the_file_or_its_last_line() {
        assert!(parse_key(RELEASE_KEY).is_some());
        assert!(parse_key(&RELEASE_KEY.replace('\n', "\r\n")).is_some());
        assert!(parse_key(RELEASE_KEY.lines().last().unwrap()).is_some());
        assert!(parse_key("").is_none());
        assert!(parse_key("untrusted comment: no key\n").is_none());
    }

    #[test]
    fn releases_after_0_5_0_have_a_signature() {
        let signed = |text: &str| is_signed(&text.parse().unwrap());
        assert!(!signed("0.4.0"));
        assert!(!signed("0.5.0"));
        assert!(signed("0.5.1"));
        assert!(signed("0.6.0-rc.1"));
        assert!(signed("0.6.0"));
        assert!(signed("1.0.0"));
    }
}
