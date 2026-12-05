//! Ed25519 keys and detached manifest signatures.

use crate::{Error, Result};
use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use serde::{Deserialize, Serialize};
use std::fmt;

/// A public key trusted to sign channel manifests. Written as 64 lowercase
/// hex characters (the 32-byte Ed25519 public key).
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct PublicKey(pub(crate) VerifyingKey);

impl PublicKey {
    pub fn from_hex(s: &str) -> Result<PublicKey> {
        let bytes: [u8; 32] = decode_fixed(s.trim()).ok_or_else(|| Error::MalformedSignature(format!("bad public key {s:?}")))?;
        VerifyingKey::from_bytes(&bytes).map(PublicKey).map_err(|_| Error::MalformedSignature(format!("bad public key {s:?}")))
    }
    pub fn to_hex(&self) -> String {
        hex::encode(self.0.to_bytes())
    }
}

impl fmt::Debug for PublicKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "PublicKey({})", self.to_hex())
    }
}

/// A signing key for release tooling. Written as 64 lowercase hex characters
/// (the 32-byte Ed25519 seed). Its `Debug` output never shows the key.
#[derive(Clone)]
pub struct SecretKey(SigningKey);

impl SecretKey {
    /// A new random key from the operating system's random source.
    pub fn generate() -> SecretKey {
        let mut seed = [0u8; 32];
        getrandom::fill(&mut seed).expect("the OS random source is unavailable");
        SecretKey(SigningKey::from_bytes(&seed))
    }
    pub fn from_hex(s: &str) -> Result<SecretKey> {
        let seed: [u8; 32] = decode_fixed(s.trim()).ok_or_else(|| Error::Malformed("bad secret key: expected 64 hex characters".into()))?;
        Ok(SecretKey(SigningKey::from_bytes(&seed)))
    }
    pub fn to_hex(&self) -> String {
        hex::encode(self.0.to_bytes())
    }
    pub fn public(&self) -> PublicKey {
        PublicKey(self.0.verifying_key())
    }
}

impl fmt::Debug for SecretKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "SecretKey(public {})", self.public().to_hex())
    }
}

#[derive(Serialize, Deserialize)]
pub(crate) struct SignatureFile {
    pub signatures: Vec<SignatureEntry>,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct SignatureEntry {
    pub key: String,
    pub sig: String,
}

/// Signs the exact manifest bytes with each key and returns the detached
/// signature file (`manifest.json.sig`). Several keys allow key rotation.
pub fn sign_manifest(manifest: &[u8], keys: &[&SecretKey]) -> Vec<u8> {
    let file = SignatureFile {
        signatures: keys
            .iter()
            .map(|k| SignatureEntry { key: k.public().to_hex(), sig: hex::encode(k.0.sign(manifest).to_bytes()) })
            .collect(),
    };
    let mut out = serde_json::to_vec_pretty(&file).expect("signature file serializes");
    out.push(b'\n');
    out
}

/// Checks the detached signature file against the trusted keys. Succeeds if
/// any trusted key's signature verifies; signatures by unknown keys are
/// ignored.
pub(crate) fn verify_signature(manifest: &[u8], signature: &[u8], trusted: &[PublicKey]) -> Result<()> {
    let file: SignatureFile = serde_json::from_slice(signature).map_err(|e| Error::MalformedSignature(e.to_string()))?;
    let mut saw_trusted = false;
    for entry in &file.signatures {
        let Ok(key) = PublicKey::from_hex(&entry.key) else { continue };
        if !trusted.contains(&key) {
            continue;
        }
        saw_trusted = true;
        let bytes: [u8; 64] = decode_fixed(&entry.sig).ok_or_else(|| Error::MalformedSignature("signature must be 128 hex characters".into()))?;
        if key.0.verify_strict(manifest, &Signature::from_bytes(&bytes)).is_ok() {
            return Ok(());
        }
    }
    Err(if saw_trusted { Error::BadSignature } else { Error::UnknownKey })
}

fn decode_fixed<const N: usize>(s: &str) -> Option<[u8; N]> {
    let bytes = hex::decode(s).ok()?;
    bytes.try_into().ok()
}
