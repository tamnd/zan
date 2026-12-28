//! Sign the checksum file of a fake release.

#![allow(dead_code, unreachable_pub)]

use minisign::{KeyAlgorithm, KeyPair};

/// A new key that signs releases as the release workflow does.
pub struct Signer {
    pair: KeyPair,
    /// The public key, for `ZAN_RELEASE_KEY`.
    pub key: String,
}

impl std::fmt::Debug for Signer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Signer")
            .field("key", &self.key)
            .finish_non_exhaustive()
    }
}

impl Signer {
    pub fn new() -> Self {
        let pair = KeyPair::generate_unencrypted_keypair(KeyAlgorithm::Ed25519).unwrap();
        let key = pair.pk.to_base64();
        Self { pair, key }
    }

    /// The signature of `sums`, the checksum file of the release `version`.
    pub fn sign(&self, version: &str, sums: &[u8]) -> String {
        let comment = format!("zan {version}");
        minisign::sign(None, &self.pair.sk, sums, Some(&comment), None)
            .unwrap()
            .into_string()
    }
}
