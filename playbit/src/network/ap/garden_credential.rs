//! Garden's public account verifier and opaque recovery package on the AP service.
use super::operation::is_hex;
#[cfg(feature = "ap-identity")]
use crate::store::Id;

/// Raw v1 verifier and proof begin with 01, followed by Ed25519 and ML-DSA-65.
pub fn valid_verifier(text: &str) -> bool {
    is_hex(text, 2 * (1 + 32 + 1952)) && text.starts_with("01")
}

pub fn valid_signature(text: &str) -> bool {
    is_hex(text, 2 * (1 + 64 + 3309)) && text.starts_with("01")
}

/// v1 || AES-256-GCM nonce || encrypted 68-byte GAC1 || tag.
pub fn valid_recovery(text: &str) -> bool {
    is_hex(text, 2 * (1 + 12 + 68 + 16)) && text.starts_with("01")
}

/// The preceding authorized signer and the proposed signer sign distinct roles.
/// Inputs are raw wire bytes, including each version prefix.
#[cfg(feature = "ap-identity")]
pub fn update_digest(
    proposed: bool,
    account: Id,
    operation: Id,
    revision: u64,
    previous: &[u8],
    public: &[u8],
    recovery: &[u8],
) -> [u8; 32] {
    use ring::digest::{Context, SHA256, digest as hash};
    let mut digest = Context::new(&SHA256);
    digest.update(b"garden.account.authority.v1\0");
    digest.update(&[u8::from(proposed)]);
    digest.update(account.as_bytes());
    digest.update(operation.as_bytes());
    digest.update(&revision.to_be_bytes());
    for part in [previous, public, recovery] {
        digest.update(hash(&SHA256, part).as_ref());
    }
    let mut out = [0; 32];
    out.copy_from_slice(digest.finish().as_ref());
    out
}
