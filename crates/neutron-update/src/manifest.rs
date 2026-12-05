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
use std::sync::atomic::{AtomicBool, Ordering};

/// The manifest format this crate reads.
pub const FORMAT: u32 = 1;

/// Longest a manifest may be valid, `expires - issued` (30 days). A signed
/// manifest can be replayed until it expires, so this bounds how long a
/// stale one can hide a revocation.
pub const MAX_VALIDITY: u64 = 30 * 24 * 60 * 60;

/// How far `issued` may be ahead of the local clock (1 hour).
pub const MAX_CLOCK_SKEW: u64 = 60 * 60;

static ALLOW_FILE_URLS: AtomicBool = AtomicBool::new(false);

/// Accept `file://` archive and manifest URLs, for tests and local mirrors.
/// Off by default: a signed manifest could otherwise make the updater open
/// any local path, such as a FIFO or, on Windows, a UNC share.
pub fn allow_file_urls(allow: bool) {
    ALLOW_FILE_URLS.store(allow, Ordering::Relaxed);
}

pub(crate) fn file_urls_allowed() -> bool {
    ALLOW_FILE_URLS.load(Ordering::Relaxed)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Manifest {
    pub format: u32,
    /// Channel name, such as `stable`. Verification checks it, so a
    /// manifest from one channel cannot be served as another.
    pub channel: String,
    /// Increases with every published manifest.
    pub serial: u64,
    /// Unix seconds when the manifest was signed. Refused when more than
    /// [`MAX_CLOCK_SKEW`] ahead of the clock or more than [`MAX_VALIDITY`]
    /// before `expires`.
    pub issued: u64,
    /// Unix seconds after which the manifest is refused.
    pub expires: u64,
    #[serde(default)]
    pub cores: Vec<CoreRelease>,
    #[serde(default)]
    pub particles: Vec<ParticleRelease>,
}

// Unknown fields are refused: a misspelled `insecure` or `rollout` would
// otherwise default to secure and fully rolled out.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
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
    /// The accepted manifest's `issued`. Verification never treats the
    /// clock as earlier than this, so setting the clock back does not make
    /// expired manifests valid again.
    #[serde(default)]
    pub issued: u64,
}

/// Verifies a manifest against its detached signature file and returns it.
///
/// Rejects, in this order: a signature file with no signature by a trusted
/// key ([`Error::UnknownKey`]), a trusted signature that does not verify
/// ([`Error::BadSignature`]), malformed JSON or values, another format or
/// channel, `expires <= now`, an `issued` in the future or too long before
/// `expires`, and a serial lower than `last.serial` (or equal with different
/// bytes) ([`Error::Replayed`]). `now` is taken as at least `last.issued`.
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
    let now = now.max(last.map_or(0, |l| l.issued));
    if parsed.expires <= now {
        return Err(Error::Expired { expires: parsed.expires, now });
    }
    if parsed.issued > now.saturating_add(MAX_CLOCK_SKEW) {
        return Err(Error::Malformed(format!("issued {} is in the future (now {now})", parsed.issued)));
    }
    if parsed.expires < parsed.issued || parsed.expires - parsed.issued > MAX_VALIDITY {
        return Err(Error::Malformed(format!("expires must be at most {MAX_VALIDITY} s after issued")));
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
    // Hold a lock on a sibling file for the read-verify-write, so two
    // concurrent accepts cannot move the serial backward.
    let lock_path = state_file.with_extension("lock");
    if let Some(dir) = lock_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(dir)?;
    }
    let lock = fs::OpenOptions::new().create(true).truncate(false).write(true).open(&lock_path)?;
    lock.lock()?;
    let last = load_last_seen(state_file)?;
    let parsed = verify_manifest(manifest, signature, trusted, channel, now, last.as_ref())?;
    let state = LastSeen { serial: parsed.serial, sha256: sha256_hex(manifest), issued: parsed.issued };
    if last.as_ref() != Some(&state) {
        write_atomic(state_file, &serde_json::to_vec_pretty(&state).expect("state serializes"))?;
    }
    Ok(parsed)
}

/// Versions are dot-separated decimal numbers without leading zeros, so
/// each version has exactly one spelling: `156.0.2.01` or `156.0.2.1.0`
/// could otherwise dodge an `insecure` entry for `156.0.2.1`.
fn canonical_version(v: &str) -> bool {
    !v.is_empty()
        && v.split('.').all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()) && (p == "0" || !p.starts_with('0')))
        && EngineVersion::parse(v).is_some()
}

fn validate(m: &Manifest) -> Result<()> {
    let bad = |m: String| Err(Error::Malformed(m));
    if m.serial == u64::MAX {
        return bad("serial must be less than 2^64 - 1".into());
    }
    let mut seen = std::collections::BTreeSet::new();
    for c in &m.cores {
        if !neutron_manager::valid_engine(&c.engine) || !canonical_version(&c.version) {
            return bad(format!("core {:?} {:?}: bad engine or version", c.engine, c.version));
        }
        // EngineVersion compares 1.0 and 1.0.0 equal; one entry per version.
        if !seen.insert((c.engine.clone(), c.engine_version())) {
            return bad(format!("core {} is listed twice", c.label()));
        }
        if c.rollout > 100 {
            return bad(format!("core {}: rollout must be 0 to 100", c.label()));
        }
        for (platform, a) in &c.archives {
            check_archive(a).map_err(|e| Error::Malformed(format!("core {} {platform}: {e}", c.label())))?;
        }
    }
    let mut ids = std::collections::HashSet::new();
    for p in &m.particles {
        if p.id.is_empty() || p.version.is_empty() {
            return bad("particle release with empty id or version".into());
        }
        if !ids.insert(&p.id) {
            return bad(format!("particle {} is listed twice", p.id));
        }
        check_archive(&p.archive).map_err(|e| Error::Malformed(format!("particle {}: {e}", p.id)))?;
    }
    Ok(())
}

fn check_archive(a: &Archive) -> Result<(), String> {
    if a.sha256.len() != 64 || !a.sha256.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) {
        return Err("sha256 must be 64 lowercase hex characters".into());
    }
    if !(a.url.starts_with("https://") || (file_urls_allowed() && a.url.starts_with("file://"))) {
        return Err(format!("url {:?} must be https://", a.url));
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

    #[test]
    fn rejects_entries_that_could_dodge_a_revocation() {
        let key = SecretKey::generate();
        let check = |cores: Vec<serde_json::Value>| {
            let m = manifest_json("stable", 1, NOW + 10, cores);
            verify_manifest(&m, &sign_manifest(&m, &[&key]), &[key.public()], "stable", NOW, None)
        };
        let revoked = || core_release("chromium", "156.0.2.1", 100, true);
        for twin in ["156.0.2.1", "156.0.2.1.0", "156.0.2.01", "+156.0.2.1"] {
            assert!(matches!(check(vec![revoked(), core_release("chromium", twin, 100, false)]), Err(Error::Malformed(_))), "{twin}");
        }
        assert!(matches!(check(vec![core_release("../../outside", "1.0", 100, false)]), Err(Error::Malformed(_))));
        // A misspelled field is refused, not read as secure and fully rolled out.
        let mut typo = core_release("chromium", "156.0.3.1", 0, false);
        typo["Insecure"] = true.into();
        assert!(matches!(check(vec![typo]), Err(Error::Malformed(_))));
        assert!(check(vec![revoked(), core_release("chromium", "156.0.3.1", 100, false)]).is_ok());
    }

    #[test]
    fn bounds_issued_expiry_and_serial() {
        let key = SecretKey::generate();
        let with = |serial: u64, issued: u64, expires: u64| {
            let m = String::from_utf8(manifest_json("stable", serial, expires, vec![])).unwrap();
            let m = serde_json::to_vec(&{
                let mut v: serde_json::Value = serde_json::from_str(&m).unwrap();
                v["issued"] = issued.into();
                v
            })
            .unwrap();
            let sig = sign_manifest(&m, &[&key]);
            (m, sig)
        };
        let day = 24 * 60 * 60;
        let ok = |(m, sig): (Vec<u8>, Vec<u8>)| verify_manifest(&m, &sig, &[key.public()], "stable", NOW, None);
        assert!(ok(with(1, NOW - day, NOW + 14 * day)).is_ok());
        assert!(matches!(ok(with(1, NOW + 2 * MAX_CLOCK_SKEW, NOW + 3 * day)), Err(Error::Malformed(_))), "issued in the future");
        assert!(matches!(ok(with(1, NOW, NOW + MAX_VALIDITY + 1)), Err(Error::Malformed(_))), "valid too long");
        assert!(matches!(ok(with(u64::MAX, NOW, NOW + day)), Err(Error::Malformed(_))), "serial at the maximum");

        // Once a manifest issued at T is accepted, a clock set back before T
        // does not revive manifests that expired before T.
        let tmp = tempdir();
        let state = tmp.join("state.json");
        let (m, sig) = with(5, NOW, NOW + day);
        accept_manifest(&m, &sig, &[key.public()], "stable", NOW, &state).unwrap();
        let (old, old_sig) = with(6, NOW - 10 * day, NOW - 5 * day);
        assert!(matches!(accept_manifest(&old, &old_sig, &[key.public()], "stable", NOW - 20 * day, &state), Err(Error::Expired { .. })));
    }

    #[test]
    fn signatures_are_bound_to_manifests_and_bounded() {
        use ed25519_dalek::Signer;
        let key = SecretKey::generate();
        let (m, _) = signed(1, NOW + 10, &key);
        // A signature over the bare bytes, made by the same key for another
        // purpose, is not a manifest signature.
        let bare = format!(
            r#"{{"signatures":[{{"key":"{}","sig":"{}"}}]}}"#,
            key.public().to_hex(),
            hex::encode(key.0.sign(&m).to_bytes())
        );
        assert!(matches!(verify_manifest(&m, bare.as_bytes(), &[key.public()], "stable", NOW, None), Err(Error::BadSignature)));
        let huge = vec![b' '; crate::keys::MAX_SIGNATURE_FILE + 1];
        assert!(matches!(verify_manifest(&m, &huge, &[key.public()], "stable", NOW, None), Err(Error::MalformedSignature(_))));
    }
}
