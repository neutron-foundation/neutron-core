//! Release channels for cores and particles: signed channel manifests,
//! verified downloads and installs, staged rollout with rollback, refusal of
//! insecure cores, and garbage collection of cores no particle uses.
//!
//! The formats are documented in `docs/updates.md`. Times are Unix seconds
//! and are passed in (see [`unix_now`]) so callers and tests control them.

mod fetch;
mod keys;
mod manifest;
mod particles;
mod policy;
mod sources;
mod usage;

pub use fetch::{download_verified, download_verified_with, extract_tar_gz, fetch_bytes, fetch_manifest, install_core, install_core_with, install_particle};
pub use particles::{
    channel_dirs, forget_gone_packages, forget_particle, package_gone, lease_particle, particle_versions, register_particle, registered_particles, remove_particle_version, versions_dir,
    versions_root, ParticleLease,
    ParticleRegistration, UPDATE_SOURCE_FILE,
};
pub use sources::{core_source, forget_core, record_source, sources_in_use, PackageSource, SOURCES_FILE};
pub use keys::{sign_manifest, PublicKey, SecretKey};
pub use manifest::{
    accept_manifest, allow_file_urls, load_last_seen, verify_manifest, Archive, CoreRelease, LastSeen, Manifest, ParticleRelease,
    FORMAT, MAX_CLOCK_SKEW, MAX_VALIDITY,
};
pub use policy::{
    apply_action, channels_in_use, core_channel, current_platform, in_rollout, insecure_installed, major, plan_core_updates,
    record_revocations, rollout_bucket, select_core, select_for_requirement, CHANNELS_FILE,
    Action, InsecureCore, MachineId,
};
pub use usage::{collect_garbage, collect_garbage_of, gc_candidates, read_usage, record_use, usage_file, GcReport, GC_AGE};

use std::fmt;
use std::io;

#[derive(Debug)]
pub enum Error {
    /// The signature file is not valid JSON or a signature is malformed.
    MalformedSignature(String),
    /// A trusted key signed the manifest, but the signature does not verify.
    BadSignature,
    /// No signature was made by a trusted key.
    UnknownKey,
    /// The manifest is not valid JSON or breaks a format rule.
    Malformed(String),
    UnsupportedFormat(u32),
    WrongChannel { expected: String, found: String },
    Expired { expires: u64, now: u64 },
    /// The manifest is older than (or differs at the same serial from) the
    /// last accepted one: a replay or a rollback attack.
    Replayed { serial: u64, last: u64 },
    UnsupportedUrl(String),
    Download(String),
    SizeMismatch { expected: u64, actual: u64 },
    HashMismatch { expected: String, actual: String },
    UnsafeArchive(String),
    /// The archive's contents do not match the release that listed it.
    ContentMismatch(String),
    /// The release is marked insecure and must not be installed.
    Insecure { release: String, advisory: Option<String> },
    NoArchive { release: String, platform: String },
    InvalidParticleId(String),
    /// The caller's progress callback asked to stop.
    Cancelled,
    Io(io::Error),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::MalformedSignature(m) => write!(f, "malformed signature file: {m}"),
            Error::BadSignature => write!(f, "manifest signature does not verify"),
            Error::UnknownKey => write!(f, "manifest is not signed by a trusted key"),
            Error::Malformed(m) => write!(f, "malformed manifest: {m}"),
            Error::UnsupportedFormat(v) => write!(f, "unsupported manifest format {v}"),
            Error::WrongChannel { expected, found } => write!(f, "manifest is for channel {found:?}, expected {expected:?}"),
            Error::Expired { expires, now } => write!(f, "manifest expired at {expires} (now {now})"),
            Error::Replayed { serial, last } => write!(f, "manifest serial {serial} is not newer than the last accepted serial {last}"),
            Error::UnsupportedUrl(u) => write!(f, "unsupported URL {u:?}: only https:// is allowed (file:// only when enabled with allow_file_urls)"),
            Error::Download(m) => write!(f, "download failed: {m}"),
            Error::SizeMismatch { expected, actual } => write!(f, "size mismatch: expected {expected} bytes, got {actual}"),
            Error::HashMismatch { expected, actual } => write!(f, "SHA-256 mismatch: expected {expected}, got {actual}"),
            Error::UnsafeArchive(m) => write!(f, "unsafe archive: {m}"),
            Error::ContentMismatch(m) => write!(f, "archive does not match its release: {m}"),
            Error::Insecure { release, advisory } => match advisory {
                Some(a) => write!(f, "{release} is marked insecure: {a}"),
                None => write!(f, "{release} is marked insecure"),
            },
            Error::NoArchive { release, platform } => write!(f, "{release} has no archive for {platform}"),
            Error::InvalidParticleId(id) => write!(f, "invalid particle ID {id:?}"),
            Error::Cancelled => write!(f, "cancelled"),
            Error::Io(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Io(e) => Some(e),
            _ => None,
        }
    }
}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Error {
        Error::Io(e)
    }
}

pub type Result<T, E = Error> = std::result::Result<T, E>;

/// The current time in Unix seconds.
pub fn unix_now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// Writes a file by writing a sibling temporary file and renaming it over
/// the target, so readers never see a partial file.
pub use neutron_manager::create_private_dir;

/// Runs `f` holding `root`'s metadata lock, which every read-modify-write
/// of `channels.json`, `sources.json`, and `revoked.json` takes, so
/// concurrent updaters and first starts never drop each other's entries.
/// Not reentrant: `f` must not take it again.
fn with_metadata_lock<T>(root: &std::path::Path, f: impl FnOnce() -> io::Result<T>) -> io::Result<T> {
    std::fs::create_dir_all(root)?;
    let lock = std::fs::File::create(root.join(".metadata.lock"))?;
    lock.lock()?;
    f()
}

fn write_atomic(path: &std::path::Path, bytes: &[u8]) -> io::Result<()> {
    let dir = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(std::path::Path::new("."));
    std::fs::create_dir_all(dir)?;
    let mut tmp = tempfile::Builder::new().prefix(".neutron-").suffix(".tmp").tempfile_in(dir)?;
    io::Write::write_all(&mut tmp, bytes)?;
    tmp.as_file().sync_all()?;
    tmp.persist(path).map_err(|e| e.error)?;
    Ok(())
}

#[cfg(test)]
mod testutil;
#[cfg(test)]
pub(crate) use manifest::sha256_hex as sha256_of;
