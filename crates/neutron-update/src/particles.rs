//! Particle updates. A packaged particle (one `neutron build` made) lives
//! where it cannot be changed in place, such as an AppImage, an MSIX
//! package, or a signed `.app`, so newer versions from the package's own
//! channel are installed per user, under the Neutron data directory:
//!
//! - `particles/<id>/update-source.json`: the channel the packaged particle
//!   names, where the package is, and the packaged version
//!   ([`ParticleRegistration`]). Written by each packaged start.
//! - `particles/<id>/versions/<version>/`: installed updates. Dot names are
//!   partial installs or versions being removed.
//!
//! A packaged start runs the newest installed version that is newer than
//! the package and came from its channel, holding a lease on it
//! ([`lease_particle`]) so that [`remove_particle_version`] never removes a
//! version that is running.

use crate::sources::PackageSource;
use crate::write_atomic;
use serde::{Deserialize, Serialize};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

pub const UPDATE_SOURCE_FILE: &str = "update-source.json";

/// What a packaged start records for `neutron update`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParticleRegistration {
    /// The package's channel, from its `.neutron-channel.json`.
    #[serde(flatten)]
    pub source: PackageSource,
    /// The package: the particle directory, or the AppImage file. Once it
    /// is gone the app was uninstalled, and its updates go too.
    pub packaged: PathBuf,
    /// The packaged particle's version. Only newer releases are installed.
    pub version: String,
}

fn particle_dir(data: &Path, id: &str) -> PathBuf {
    data.join("particles").join(id)
}

/// Where the updates of particle `id` are installed, one directory per
/// version.
pub fn versions_dir(data: &Path, id: &str) -> PathBuf {
    particle_dir(data, id).join("versions")
}

/// Records `registration` for particle `id`, unless it is already recorded.
pub fn register_particle(data: &Path, id: &str, registration: &ParticleRegistration) -> io::Result<()> {
    if !crate::usage::valid_id(id) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, format!("invalid particle ID {id:?}")));
    }
    let path = particle_dir(data, id).join(UPDATE_SOURCE_FILE);
    // A path that is not UTF-8 cannot be recorded.
    let bytes = serde_json::to_vec_pretty(registration).map_err(io::Error::other)?;
    if fs::read(&path).is_ok_and(|old| old == bytes) {
        return Ok(());
    }
    write_atomic(&path, &bytes)
}

/// Forgets particle `id`'s registration, so `neutron update` stops
/// updating it.
pub fn forget_particle(data: &Path, id: &str) -> io::Result<()> {
    match fs::remove_file(particle_dir(data, id).join(UPDATE_SOURCE_FILE)) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// Every registered particle with its registration, sorted by ID. A
/// registration that cannot be read is an error in its entry.
pub fn registered_particles(data: &Path) -> Vec<(String, io::Result<ParticleRegistration>)> {
    let Ok(entries) = fs::read_dir(data.join("particles")) else { return Vec::new() };
    let mut out: Vec<_> = entries
        .flatten()
        .filter_map(|e| {
            let id = e.file_name().to_str().filter(|id| crate::usage::valid_id(id))?.to_owned();
            let path = e.path().join(UPDATE_SOURCE_FILE);
            let bytes = match fs::read(&path) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => return None,
                other => other,
            };
            let parsed = bytes.and_then(|b| serde_json::from_slice::<ParticleRegistration>(&b).map_err(io::Error::other));
            Some((id, parsed.map(|r| ParticleRegistration { source: PackageSource::new(r.source.url, r.source.keys, r.source.channel), ..r })))
        })
        .collect();
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

/// The installed versions of particle `id`, oldest first. Names that are
/// not semantic versions, and dot names, are left out.
pub fn particle_versions(data: &Path, id: &str) -> Vec<(semver::Version, PathBuf)> {
    let Ok(entries) = fs::read_dir(versions_dir(data, id)) else { return Vec::new() };
    let mut out: Vec<_> = entries
        .flatten()
        .filter_map(|e| Some((semver::Version::parse(e.file_name().to_str()?).ok()?, e.path())))
        .filter(|(_, p)| p.is_dir())
        .collect();
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

/// Held while a particle runs from an installed version.
#[derive(Debug)]
pub struct ParticleLease(#[allow(dead_code)] fs::File);

/// Leases the installed particle version `dir`: a shared lock on its
/// `particle.json`, which [`remove_particle_version`] waits for nothing to
/// hold.
pub fn lease_particle(dir: &Path) -> io::Result<ParticleLease> {
    let file = fs::File::open(dir.join("particle.json"))?;
    file.lock_shared()?;
    // Removal renames the version away under the exclusive lock, so if the
    // path still holds it now, it stays until the lease goes.
    let gone = || io::Error::new(io::ErrorKind::NotFound, format!("{} was removed", dir.display()));
    let now = fs::metadata(dir.join("particle.json")).map_err(|_| gone())?;
    // The locked file must be the one there now, not one a removal took
    // away before a new version took its place. (Windows cannot rename a
    // directory with a file open in it, so there the check above is enough.)
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let held = file.metadata()?;
        if (held.dev(), held.ino()) != (now.dev(), now.ino()) {
            return Err(gone());
        }
    }
    #[cfg(not(unix))]
    let _ = now;
    Ok(ParticleLease(file))
}

/// Removes the installed particle version `dir`. Fails with *resource busy*
/// while a running particle holds a lease on it.
pub fn remove_particle_version(dir: &Path) -> io::Result<()> {
    let name = dir.file_name().ok_or_else(|| io::Error::other("version directory has no name"))?.to_string_lossy().into_owned();
    let trash = dir.with_file_name(format!(".{name}.removing"));
    if trash.exists() {
        fs::remove_dir_all(&trash)?;
    }
    match fs::File::open(dir.join("particle.json")) {
        Ok(file) => {
            match file.try_lock() {
                Ok(()) => {}
                Err(fs::TryLockError::WouldBlock) => {
                    return Err(io::Error::new(io::ErrorKind::ResourceBusy, format!("{} is in use by a running particle", dir.display())))
                }
                Err(fs::TryLockError::Error(e)) => return Err(e),
            }
            // Windows refuses to rename a directory with an open file in
            // it; a lease taken in between keeps particle.json open and
            // makes the rename fail instead.
            #[cfg(windows)]
            drop(file);
            fs::rename(dir, &trash).map_err(|e| match e.kind() {
                io::ErrorKind::PermissionDenied if cfg!(windows) => io::Error::new(io::ErrorKind::ResourceBusy, format!("{} is in use: {e}", dir.display())),
                _ => e,
            })?;
        }
        // Nothing can lease a version without a particle.json.
        Err(e) if e.kind() == io::ErrorKind::NotFound => fs::rename(dir, &trash)?,
        Err(e) => return Err(e),
    }
    fs::remove_dir_all(&trash)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::tempdir;

    fn registration(url: &str) -> ParticleRegistration {
        ParticleRegistration {
            source: PackageSource::new(url.into(), ["AB".repeat(32)], "stable".into()),
            packaged: "/opt/chat/particle".into(),
            version: "1.0.0".into(),
        }
    }

    #[test]
    fn registers_and_lists_particles() {
        let tmp = tempdir();
        let data = tmp.path();
        register_particle(data, "com.example.chat", &registration("https://a.example")).unwrap();
        register_particle(data, "com.example.mail", &registration("https://b.example")).unwrap();
        fs::create_dir_all(data.join("particles/com.example.none")).unwrap();
        fs::create_dir_all(data.join("particles/com.example.bad")).unwrap();
        fs::write(data.join("particles/com.example.bad/update-source.json"), "{").unwrap();
        assert!(register_particle(data, "../evil", &registration("https://a.example")).is_err());
        let list = registered_particles(data);
        let ids: Vec<&str> = list.iter().map(|(id, _)| id.as_str()).collect();
        assert_eq!(ids, ["com.example.bad", "com.example.chat", "com.example.mail"]);
        assert!(list[0].1.is_err());
        // Keys come back normalized, as PackageSource compares them.
        assert_eq!(list[1].1.as_ref().unwrap().source.keys, ["ab".repeat(32)]);
        forget_particle(data, "com.example.chat").unwrap();
        forget_particle(data, "com.example.chat").unwrap();
        assert_eq!(registered_particles(data).len(), 2);
    }

    #[test]
    fn lists_versions_and_removes_only_unleased_ones() {
        let tmp = tempdir();
        let data = tmp.path();
        let versions = versions_dir(data, "com.example.chat");
        for v in ["1.10.0", "1.9.0", "1.2.0-beta.1", "junk", ".1.0.0.removing"] {
            fs::create_dir_all(versions.join(v)).unwrap();
            fs::write(versions.join(v).join("particle.json"), "{}").unwrap();
        }
        let listed: Vec<String> = particle_versions(data, "com.example.chat").into_iter().map(|(v, _)| v.to_string()).collect();
        assert_eq!(listed, ["1.2.0-beta.1", "1.9.0", "1.10.0"]);

        let running = versions.join("1.9.0");
        let lease = lease_particle(&running).unwrap();
        let busy = remove_particle_version(&running).unwrap_err();
        assert_eq!(busy.kind(), io::ErrorKind::ResourceBusy, "{busy}");
        assert!(running.join("particle.json").is_file());
        drop(lease);
        remove_particle_version(&running).unwrap();
        assert!(!running.exists());
        assert_eq!(lease_particle(&running).unwrap_err().kind(), io::ErrorKind::NotFound);
        // A stale trash directory from an interrupted removal goes too.
        fs::create_dir_all(versions.join(".1.10.0.removing")).unwrap();
        remove_particle_version(&versions.join("1.10.0")).unwrap();
        let left: Vec<String> = fs::read_dir(&versions).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        assert!(!left.iter().any(|n| n.contains("1.10.0")), "{left:?}");
    }
}
