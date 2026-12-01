//! Viewer device identities: a persistent Ed25519 keypair that proves
//! *which device* is connecting, independent of the password and of any
//! self-reported display name.
//!
//! The viewer signs the per-session auth challenge (`nonce ‖ salt`) with
//! its identity key and sends the public key alongside the password proof
//! (proto v13 `AuthResponse.identity_pub` / `identity_sig`). Because the
//! signed message is per-session challenge material, a captured
//! `(pubkey, signature)` pair cannot be replayed or transplanted onto
//! another session — possession of the private key is proven fresh every
//! time, on top of (not instead of) the password proof.
//!
//! The host hashes the public key into a fingerprint
//! (lowercase hex of SHA-256) and matches it against
//! `acl_rules[].peer_fingerprint` *after* the password handshake succeeds
//! — fingerprint rules refine the pre-handshake name/default decision:
//! `deny` refuses the session outright, `view-only` forces view-only.
//! Rule semantics live in the agent config; this module only provides
//! the keypair, the signing/verification primitives and the fingerprint
//! derivation.

use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use sha2::{Digest, Sha256};

/// Ed25519 public key length.
pub const PUBLIC_KEY_LEN: usize = 32;
/// Ed25519 signature length.
pub const SIGNATURE_LEN: usize = 64;
/// Identity seed length (the private half of the keypair).
pub const SEED_LEN: usize = 32;

/// A persistent viewer device keypair. The seed is zeroized on drop.
#[derive(Clone)]
pub struct IdentityKeypair(SigningKey);

impl std::fmt::Debug for IdentityKeypair {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Never print the seed; only the derived fingerprint.
        f.debug_struct("IdentityKeypair")
            .field("fingerprint", &self.fingerprint())
            .finish()
    }
}

impl IdentityKeypair {
    /// Generate a fresh keypair from the OS entropy source.
    pub fn generate() -> Self {
        Self(SigningKey::from_bytes(&crate::random_bytes::<SEED_LEN>()))
    }

    /// Rebuild a keypair from its 32-byte seed (a persisted
    /// `viewer_identity.key` file). Panics on a wrong-length seed the same
    /// way `SigningKey::from_bytes` does — callers pass the exact slice
    /// they read from a file they wrote.
    pub fn from_seed(seed: &[u8; SEED_LEN]) -> Self {
        Self(SigningKey::from_bytes(seed))
    }

    /// The 32-byte seed (persist this to keep the same identity).
    pub fn to_seed(&self) -> [u8; SEED_LEN] {
        self.0.to_bytes()
    }

    /// The 32-byte public key (what travels on the wire).
    pub fn public_bytes(&self) -> [u8; PUBLIC_KEY_LEN] {
        self.0.verifying_key().to_bytes()
    }

    /// Sign an arbitrary message (the auth challenge for our purposes).
    pub fn sign(&self, msg: &[u8]) -> [u8; SIGNATURE_LEN] {
        self.0.sign(msg).to_bytes()
    }

    /// The device fingerprint: lowercase hex of SHA-256 over the public
    /// key (64 hex chars). This is what ACL rules name.
    pub fn fingerprint(&self) -> String {
        fingerprint_of(&self.public_bytes())
    }
}

/// Fingerprint of a raw public key: lowercase hex SHA-256.
pub fn fingerprint_of(pub_bytes: &[u8; PUBLIC_KEY_LEN]) -> String {
    let digest = Sha256::digest(pub_bytes);
    let mut s = String::with_capacity(digest.len() * 2);
    for b in digest {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

/// Verify a signature over `msg` made by the holder of `pub_bytes`.
/// `false` on any mismatch (wrong key, wrong signature, wrong message).
pub fn verify(pub_bytes: &[u8; PUBLIC_KEY_LEN], msg: &[u8], sig: &[u8; SIGNATURE_LEN]) -> bool {
    let Ok(vk) = VerifyingKey::from_bytes(pub_bytes) else {
        return false;
    };
    let s = Signature::from_bytes(sig);
    vk.verify(msg, &s).is_ok()
}

/// The exact message the viewer signs: the 16-byte auth `nonce` followed
/// by the 16-byte auth `salt` — the same bytes the password proof is
/// bound to. Fixed order, fixed length, so the host rebuilds it byte-for-
/// byte from `AuthChallenge`.
pub fn identity_message(nonce: &[u8; 16], salt: &[u8; 16]) -> [u8; 32] {
    let mut m = [0u8; 32];
    m[..16].copy_from_slice(nonce);
    m[16..].copy_from_slice(salt);
    m
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_and_stable_fingerprint() {
        let kp = IdentityKeypair::generate();
        let seed = kp.to_seed();
        let kp2 = IdentityKeypair::from_seed(&seed);
        assert_eq!(kp.public_bytes(), kp2.public_bytes());
        assert_eq!(kp.fingerprint(), kp2.fingerprint());
        // 64 lowercase hex chars.
        assert_eq!(kp.fingerprint().len(), 64);
        assert!(kp
            .fingerprint()
            .chars()
            .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c)));
    }

    #[test]
    fn fingerprints_are_distinct_and_derive_from_the_pubkey() {
        let a = IdentityKeypair::generate();
        let b = IdentityKeypair::generate();
        assert_ne!(a.fingerprint(), b.fingerprint());
        // The free function agrees with the method.
        assert_eq!(fingerprint_of(&a.public_bytes()), a.fingerprint());
    }

    #[test]
    fn sign_verify_roundtrip_and_tampering() {
        let kp = IdentityKeypair::generate();
        let msg = identity_message(&[1u8; 16], &[2u8; 16]);
        let sig = kp.sign(&msg);
        assert!(verify(&kp.public_bytes(), &msg, &sig));
        // Wrong message (salt/nonce swapped) must not verify.
        let other = identity_message(&[2u8; 16], &[1u8; 16]);
        assert!(!verify(&kp.public_bytes(), &other, &sig));
        // Tampered signature must not verify.
        let mut bad = sig;
        bad[0] ^= 1;
        assert!(!verify(&kp.public_bytes(), &msg, &bad));
        // Wrong key must not verify.
        let other_kp = IdentityKeypair::generate();
        assert!(!verify(&other_kp.public_bytes(), &msg, &sig));
    }

    #[test]
    fn debug_never_leaks_the_seed() {
        let kp = IdentityKeypair::generate();
        let dbg = format!("{kp:?}");
        assert!(dbg.contains(&kp.fingerprint()));
        assert!(!dbg.contains(&format!("{:?}", kp.to_seed())));
    }
}
