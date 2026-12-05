//! The channel manifest and its verification.

use crate::keys::{verify_signature, PublicKey};
use crate::{write_atomic, Error, Result};
use neutron_manager::EngineVersion;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::Path;

/// The manifest format this crate reads.
pub const FORMAT: u32 = 1;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Manifest {
    pub format: u32,
    /// Channel name, such as `stable`. Verification checks it, so a
    /// manifest from one channel cannot be served as another.
    pub channel: String,
    /// Increases with every published manifest.
    pub serial: u64,
    /// Unix seconds when the manifest was signed (informational).
    #[serde(default)]
    pub issued: u64,
    /// Unix seconds after which the manifest is refused.
    pub expires: u64,
    #[serde(default)]
    pub cores: Vec<CoreRelease>,
    #[serde(default)]
    pub particles: Vec<ParticleRelease>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CoreRelease {
    pub engine: String,
    pub version: String,
    /// Archive per platform, keyed by [`crate::current_platform`] names such
    /// as `linux-x64` or `macos-arm64`.
    #[serde(default)]
    pub archives: BTreeMap<String, Archive>,
    /// Percentage (0 to 100) of machines offered this release. 0 halts the
    /// rollout and rolls back machines that already took it.
    #[serde(default = "full_rollout")]
    pub rollout: u8,
    /// Revoked: never installed or selected, and reported when installed.
    #[serde(default)]
    pub insecure: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub advisory: Option<String>,
}

fn full_rollout() -> u8 {
    100
}

impl CoreRelease {
    pub(crate) fn label(&self) -> String {
        format!("{}-{}", self.engine, self.version)
    }
    pub(crate) fn engine_version(&self) -> EngineVersion {
        EngineVersion::parse(&self.version).expect("validated when the manifest was verified")
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ParticleRelease {
    pub id: String,
    pub version: String,
    #[serde(flatten)]
    pub archive: Archive,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Archive {
    /// `https://` (or `file://`) URL of a `.tar.gz`.
    pub url: String,
    /// SHA-256 of the archive, 64 lowercase hex characters.
    pub sha256: String,
    /// Archive size in bytes.
    pub size: u64,
}

/// What is remembered about the last accepted manifest of a channel.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LastSeen {
    pub serial: u64,
    /// SHA-256 of the accepted manifest bytes.
    pub sha256: String,
}

/// Verifies a manifest against its detached signature file and returns it.
///
/// Rejects, in this order: a signature file with no signature by a trusted
/// key ([`Error::UnknownKey`]), a trusted signature that does not verify
/// ([`Error::BadSignature`]), malformed JSON or values, another format or
/// channel, `expires <= now`, and a serial lower than `last.serial` (or
/// equal with different bytes) ([`Error::Replayed`]).
pub fn verify_manifest(
    manifest: &[u8],
    signature: &[u8],
    trusted: &[PublicKey],
    channel: &str,
    now: u64,
    last: Option<&LastSeen>,
) -> Result<Manifest> {
    verify_signature(manifest, signature, trusted)?;
    let format = serde_json::from_slice::<serde_json::Value>(manifest)
        .map_err(|e| Error::Malformed(e.to_string()))?
        .get("format")
        .and_then(|f| f.as_u64())
        .ok_or_else(|| Error::Malformed("missing format".into()))?;
    if format != FORMAT as u64 {
        return Err(Error::UnsupportedFormat(format.try_into().unwrap_or(u32::MAX)));
    }
    let parsed: Manifest = serde_json::from_slice(manifest).map_err(|e| Error::Malformed(e.to_string()))?;
    validate(&parsed)?;
    if parsed.channel != channel {
        return Err(Error::WrongChannel { expected: channel.into(), found: parsed.channel });
    }
    if parsed.expires <= now {
        return Err(Error::Expired { expires: parsed.expires, now });
    }
    if let Some(last) = last {
        let same_bytes = sha256_hex(manifest) == last.sha256;
        if parsed.serial < last.serial || (parsed.serial == last.serial && !same_bytes) {
            return Err(Error::Replayed { serial: parsed.serial, last: last.serial });
        }
    }
    Ok(parsed)
}

/// Reads the last accepted manifest state, or `None` if there is none yet.
pub fn load_last_seen(state_file: &Path) -> io::Result<Option<LastSeen>> {
    match fs::read(state_file) {
        Ok(bytes) => serde_json::from_slice(&bytes).map(Some).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// [`verify_manifest`] against the state in `state_file`, then records the
/// manifest's serial there so older manifests are refused from now on.
/// Keep one state file per channel, in a directory only this user (or, for
/// the per-machine store, administrators) can write.
pub fn accept_manifest(
    manifest: &[u8],
    signature: &[u8],
    trusted: &[PublicKey],
    channel: &str,
    now: u64,
    state_file: &Path,
) -> Result<Manifest> {
    let last = load_last_seen(state_file)?;
    let parsed = verify_manifest(manifest, signature, trusted, channel, now, last.as_ref())?;
    let state = LastSeen { serial: parsed.serial, sha256: sha256_hex(manifest) };
    if last.as_ref() != Some(&state) {
        write_atomic(state_file, &serde_json::to_vec_pretty(&state).expect("state serializes"))?;
    }
    Ok(parsed)
}

fn validate(m: &Manifest) -> Result<()> {
    let bad = |m: String| Err(Error::Malformed(m));
    for c in &m.cores {
        if c.engine.is_empty() || EngineVersion::parse(&c.version).is_none() {
            return bad(format!("core {:?} {:?}: bad engine or version", c.engine, c.version));
        }
        if c.rollout > 100 {
            return bad(format!("core {}: rollout must be 0 to 100", c.label()));
        }
        for (platform, a) in &c.archives {
            check_archive(a).map_err(|e| Error::Malformed(format!("core {} {platform}: {e}", c.label())))?;
        }
    }
    for p in &m.particles {
        if p.id.is_empty() || p.version.is_empty() {
            return bad("particle release with empty id or version".into());
        }
        check_archive(&p.archive).map_err(|e| Error::Malformed(format!("particle {}: {e}", p.id)))?;
    }
    Ok(())
}

fn check_archive(a: &Archive) -> Result<(), String> {
    if a.sha256.len() != 64 || !a.sha256.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) {
        return Err("sha256 must be 64 lowercase hex characters".into());
    }
    if !(a.url.starts_with("https://") || a.url.starts_with("file://")) {
        return Err(format!("url {:?} must be https:// or file://", a.url));
    }
    Ok(())
}

pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::*;
    use crate::{sign_manifest, SecretKey};

    const NOW: u64 = 1_800_000_000;

    fn signed(serial: u64, expires: u64, key: &SecretKey) -> (Vec<u8>, Vec<u8>) {
        let m = manifest_json("stable", serial, expires, vec![core_release("chromium", "156.0.1.1", 100, false)]);
        let sig = sign_manifest(&m, &[key]);
        (m, sig)
    }

    #[test]
    fn accepts_a_valid_manifest() {
        let key = SecretKey::generate();
        let (m, sig) = signed(5, NOW + 10, &key);
        let parsed = verify_manifest(&m, &sig, &[key.public()], "stable", NOW, None).unwrap();
        assert_eq!(parsed.serial, 5);
        assert_eq!(parsed.cores[0].rollout, 100);
        assert_eq!(parsed.cores[0].archives[crate::current_platform()].size, 3);
    }

    #[test]
    fn rejects_tampered_manifest() {
        let key = SecretKey::generate();
        let (m, sig) = signed(5, NOW + 10, &key);
        let tampered = String::from_utf8(m).unwrap().replace("156.0.1.1", "156.0.1.2").into_bytes();
        assert!(matches!(verify_manifest(&tampered, &sig, &[key.public()], "stable", NOW, None), Err(Error::BadSignature)));
        // A single flipped whitespace byte also fails: the signature covers exact bytes.
        let (mut m, sig) = signed(5, NOW + 10, &key);
        m.push(b' ');
        assert!(matches!(verify_manifest(&m, &sig, &[key.public()], "stable", NOW, None), Err(Error::BadSignature)));
    }

    #[test]
    fn rejects_wrong_key() {
        let key = SecretKey::generate();
        let other = SecretKey::generate();
        let (m, sig) = signed(5, NOW + 10, &key);
        assert!(matches!(verify_manifest(&m, &sig, &[other.public()], "stable", NOW, None), Err(Error::UnknownKey)));
        assert!(matches!(verify_manifest(&m, &sig, &[], "stable", NOW, None), Err(Error::UnknownKey)));
        // An attacker re-signing a manifest with their own key is still unknown.
        let resigned = sign_manifest(&m, &[&other]);
        assert!(matches!(verify_manifest(&m, &resigned, &[key.public()], "stable", NOW, None), Err(Error::UnknownKey)));
        // A forged entry claiming the trusted key, with another key's signature, is bad.
        let forged = String::from_utf8(resigned).unwrap().replace(&other.public().to_hex(), &key.public().to_hex()).into_bytes();
        assert!(matches!(verify_manifest(&m, &forged, &[key.public()], "stable", NOW, None), Err(Error::BadSignature)));
        assert!(matches!(verify_manifest(&m, b"not json", &[key.public()], "stable", NOW, None), Err(Error::MalformedSignature(_))));
    }

    #[test]
    fn accepts_any_trusted_key_for_rotation() {
        let old = SecretKey::generate();
        let new = SecretKey::generate();
        let (m, _) = signed(5, NOW + 10, &old);
        let sig = sign_manifest(&m, &[&SecretKey::generate(), &new]);
        assert!(verify_manifest(&m, &sig, &[old.public(), new.public()], "stable", NOW, None).is_ok());
    }

    #[test]
    fn rejects_expired_manifest() {
        let key = SecretKey::generate();
        let (m, sig) = signed(5, NOW, &key);
        assert!(matches!(verify_manifest(&m, &sig, &[key.public()], "stable", NOW, None), Err(Error::Expired { .. })));
        assert!(verify_manifest(&m, &sig, &[key.public()], "stable", NOW - 1, None).is_ok());
    }

    #[test]
    fn rejects_other_channel() {
        let key = SecretKey::generate();
        let (m, sig) = signed(5, NOW + 10, &key);
        assert!(matches!(verify_manifest(&m, &sig, &[key.public()], "beta", NOW, None), Err(Error::WrongChannel { .. })));
    }

    #[test]
    fn rejects_replayed_serial_after_accepting_a_newer_one() {
        let tmp = tempdir();
        let state = tmp.join("state").join("stable.json");
        let key = SecretKey::generate();
        let trusted = [key.public()];
        let (old, old_sig) = signed(5, NOW + 100, &key);
        let (new, new_sig) = signed(6, NOW + 100, &key);
        accept_manifest(&old, &old_sig, &trusted, "stable", NOW, &state).unwrap();
        accept_manifest(&new, &new_sig, &trusted, "stable", NOW, &state).unwrap();
        assert_eq!(load_last_seen(&state).unwrap().unwrap().serial, 6);
        // Fetching the same manifest again is fine.
        accept_manifest(&new, &new_sig, &trusted, "stable", NOW, &state).unwrap();
        // The old, still validly signed and unexpired, manifest is refused.
        assert!(matches!(accept_manifest(&old, &old_sig, &trusted, "stable", NOW, &state), Err(Error::Replayed { serial: 5, last: 6 })));
        // So is a different manifest reusing serial 6.
        let other = manifest_json("stable", 6, NOW + 100, vec![]);
        let other_sig = sign_manifest(&other, &[&key]);
        assert!(matches!(accept_manifest(&other, &other_sig, &trusted, "stable", NOW, &state), Err(Error::Replayed { .. })));
        assert_eq!(load_last_seen(&state).unwrap().unwrap().serial, 6);
    }

    #[test]
    fn rejected_manifests_do_not_move_the_serial() {
        let tmp = tempdir();
        let state = tmp.join("stable.json");
        let key = SecretKey::generate();
        let (m, sig) = signed(9, NOW, &key);
        assert!(accept_manifest(&m, &sig, &[key.public()], "stable", NOW, &state).is_err());
        assert!(load_last_seen(&state).unwrap().is_none());
    }

    #[test]
    fn rejects_malformed_values_even_when_signed() {
        let key = SecretKey::generate();
        let mut release = core_release("chromium", "156.0.1.1", 100, false);
        release["archives"][crate::current_platform()]["url"] = "http://example.com/a.tar.gz".into();
        let m = manifest_json("stable", 1, NOW + 10, vec![release]);
        let sig = sign_manifest(&m, &[&key]);
        assert!(matches!(verify_manifest(&m, &sig, &[key.public()], "stable", NOW, None), Err(Error::Malformed(_))));
        let m = String::from_utf8(manifest_json("stable", 1, NOW + 10, vec![])).unwrap().replace("\"format\": 1", "\"format\": 2").into_bytes();
        let sig = sign_manifest(&m, &[&key]);
        assert!(matches!(verify_manifest(&m, &sig, &[key.public()], "stable", NOW, None), Err(Error::UnsupportedFormat(2))));
    }
}
