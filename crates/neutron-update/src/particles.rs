//! Particle updates. A packaged particle (one `neutron build` made) lives
//! where it cannot be changed in place, such as an AppImage, an MSIX
//! package, or a signed `.app`, so newer versions from the package's own
//! channel are installed per user, under the Neutron data directory:
//!
//! - `particles/<id>/update-source.json`: one [`ParticleRegistration`] per
//!   installed package of the particle (a `.deb` and an AppImage, or a
//!   stable and a beta build, are two), keyed by where the package is.
//!   Written by each packaged start.
//! - `particles/<id>/versions/<channel>/<version>/`: installed updates, in a
//!   directory per channel ([`PackageSource::id`]), so two channels' builds
//!   of one version never meet. Dot names are partial installs or versions
//!   being removed.
//!
//! A packaged start runs the newest installed update from its channel that
//! is newer than the package, holding a lease on it ([`lease_particle`]) so
//! that [`remove_particle_version`] never removes a version that is running.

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
    /// is gone that package was uninstalled.
    pub packaged: PathBuf,
    /// The packaged particle's version. Only newer releases are installed.
    pub version: String,
}

#[derive(Default, Serialize, Deserialize)]
struct Registrations {
    packages: Vec<ParticleRegistration>,
}

fn particle_dir(data: &Path, id: &str) -> PathBuf {
    data.join("particles").join(id)
}

/// Where particle `id`'s updates from every channel are installed.
pub fn versions_root(data: &Path, id: &str) -> PathBuf {
    particle_dir(data, id).join("versions")
}

/// Where particle `id`'s updates from `source` are installed, one
/// directory per version.
pub fn versions_dir(data: &Path, id: &str, source: &PackageSource) -> PathBuf {
    versions_root(data, id).join(source.id())
}

/// Reads a registrations file. An entry that does not parse is left out,
/// so it costs only itself; a file that is not a registrations object at
/// all is `InvalidData`.
fn read_registrations(path: &Path) -> io::Result<Vec<ParticleRegistration>> {
    let value: serde_json::Value = serde_json::from_slice(&fs::read(path)?).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let entries = value.get("packages").and_then(|p| p.as_array()).ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "no packages list"))?;
    Ok(entries
        .iter()
        .filter_map(|e| serde_json::from_value::<ParticleRegistration>(e.clone()).ok())
        .map(|r| ParticleRegistration { source: PackageSource::new(r.source.url, r.source.keys, r.source.channel), ..r })
        .collect())
}

/// Particle `id`'s registration lock, taken exclusively by writers and
/// shared by readers (Windows cannot replace a file someone has open).
fn lock(data: &Path, id: &str, exclusive: bool) -> io::Result<fs::File> {
    let dir = particle_dir(data, id);
    crate::create_private_dir(&dir)?;
    let lock = fs::OpenOptions::new().create(true).truncate(false).write(true).open(dir.join(".update-source.lock"))?;
    if exclusive { lock.lock()? } else { lock.lock_shared()? }
    Ok(lock)
}

/// Whether the package at `path` is gone. Only "not found" counts; any
/// other error might be passing.
pub fn package_gone(path: &Path) -> bool {
    matches!(fs::symlink_metadata(path), Err(e) if e.kind() == io::ErrorKind::NotFound)
}

/// Changes particle `id`'s registrations under its lock. An empty list
/// removes the file. A file that is not a registrations object at all is
/// replaced (nothing in it can be kept); any other read error is returned,
/// so other packages' entries are never dropped.
fn change<T>(data: &Path, id: &str, f: impl FnOnce(&mut Vec<ParticleRegistration>) -> T) -> io::Result<T> {
    if !crate::usage::valid_id(id) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, format!("invalid particle ID {id:?}")));
    }
    let _lock = lock(data, id, true)?;
    let path = particle_dir(data, id).join(UPDATE_SOURCE_FILE);
    let mut list = match read_registrations(&path) {
        Ok(l) => l,
        Err(e) if matches!(e.kind(), io::ErrorKind::NotFound | io::ErrorKind::InvalidData) => Vec::new(),
        Err(e) => return Err(e),
    };
    let before = list.clone();
    let out = f(&mut list);
    if list == before && path.is_file() == !list.is_empty() {
        return Ok(out);
    }
    if list.is_empty() {
        return match fs::remove_file(&path) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(out),
        };
    }
    // A path that is not UTF-8 cannot be recorded.
    write_atomic(&path, &serde_json::to_vec_pretty(&Registrations { packages: list }).map_err(io::Error::other)?)?;
    Ok(out)
}

/// Records `registration` for particle `id`, replacing the entry for the
/// same package.
pub fn register_particle(data: &Path, id: &str, registration: &ParticleRegistration) -> io::Result<()> {
    change(data, id, |list| match list.iter_mut().find(|r| r.packaged == registration.packaged) {
        Some(r) => *r = registration.clone(),
        None => list.push(registration.clone()),
    })
}

/// Forgets the package at `packaged` of particle `id`, so `neutron update`
/// stops updating it for that package.
pub fn forget_particle(data: &Path, id: &str, packaged: &Path) -> io::Result<()> {
    change(data, id, |list| list.retain(|r| r.packaged != packaged))
}

/// Forgets particle `id`'s packages that are gone ([`package_gone`]),
/// checked under the lock so a start that registers meanwhile is kept.
/// Returns the forgotten entries.
pub fn forget_gone_packages(data: &Path, id: &str) -> io::Result<Vec<ParticleRegistration>> {
    change(data, id, |list| {
        let (gone, live): (Vec<_>, Vec<_>) = std::mem::take(list).into_iter().partition(|r| package_gone(&r.packaged));
        *list = live;
        gone
    })
}

/// Every particle with registered packages or installed updates, sorted
/// by ID. One with updates but no registrations has an empty list, so its
/// updates are still cleaned up. A file that cannot be read is an error in
/// its entry.
pub fn registered_particles(data: &Path) -> Vec<(String, io::Result<Vec<ParticleRegistration>>)> {
    let Ok(entries) = fs::read_dir(data.join("particles")) else { return Vec::new() };
    let mut out: Vec<_> = entries
        .flatten()
        .filter_map(|e| {
            let id = e.file_name().to_str().filter(|id| crate::usage::valid_id(id))?.to_owned();
            let path = e.path().join(UPDATE_SOURCE_FILE);
            if !path.exists() && !e.path().join("versions").is_dir() {
                return None;
            }
            let read = lock(data, &id, false).and_then(|_lock| read_registrations(&path));
            match read {
                Err(e) if e.kind() == io::ErrorKind::NotFound => Some((id, Ok(Vec::new()))),
                other => Some((id, other)),
            }
        })
        .collect();
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

/// The channel directories under particle `id`'s versions, by name
/// ([`PackageSource::id`]). Dot names are left out.
pub fn channel_dirs(data: &Path, id: &str) -> Vec<(String, PathBuf)> {
    let Ok(entries) = fs::read_dir(versions_root(data, id)) else { return Vec::new() };
    let mut out: Vec<_> = entries
        .flatten()
        .filter_map(|e| Some((e.file_name().to_str().filter(|n| !n.starts_with('.'))?.to_owned(), e.path())))
        .filter(|(_, p)| p.is_dir())
        .collect();
    out.sort();
    out
}

/// The installed versions in a versions directory, oldest first. Names
/// that are not semantic versions, and dot names, are left out.
pub fn particle_versions(dir: &Path) -> Vec<(semver::Version, PathBuf)> {
    let Ok(entries) = fs::read_dir(dir) else { return Vec::new() };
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

    fn registration(url: &str, packaged: &str) -> ParticleRegistration {
        ParticleRegistration { source: PackageSource::new(url.into(), ["AB".repeat(32)], "stable".into()), packaged: packaged.into(), version: "1.0.0".into() }
    }

    #[test]
    fn registers_one_entry_per_package() {
        let tmp = tempdir();
        let data = tmp.path();
        let (deb, image) = (registration("https://a.example", "/opt/chat"), registration("https://b.example", "/home/u/Chat.AppImage"));
        register_particle(data, "com.example.chat", &deb).unwrap();
        register_particle(data, "com.example.chat", &image).unwrap();
        // A newer start of the same package replaces its entry only.
        let newer = ParticleRegistration { version: "1.1.0".into(), ..deb.clone() };
        register_particle(data, "com.example.chat", &newer).unwrap();
        register_particle(data, "com.example.mail", &deb).unwrap();
        fs::create_dir_all(data.join("particles/com.example.bad")).unwrap();
        fs::write(data.join("particles/com.example.bad/update-source.json"), "{").unwrap();
        assert!(register_particle(data, "../evil", &deb).is_err());
        let list = registered_particles(data);
        let ids: Vec<&str> = list.iter().map(|(id, _)| id.as_str()).collect();
        assert_eq!(ids, ["com.example.bad", "com.example.chat", "com.example.mail"]);
        assert!(list[0].1.is_err());
        let chat = list[1].1.as_ref().unwrap();
        assert_eq!(chat, &[newer.clone(), image.clone()]);
        // Keys come back normalized, as PackageSource compares them.
        assert_eq!(chat[0].source.keys, ["ab".repeat(32)]);
        forget_particle(data, "com.example.chat", Path::new("/opt/chat")).unwrap();
        forget_particle(data, "com.example.chat", Path::new("/opt/chat")).unwrap();
        assert_eq!(registered_particles(data)[1].1.as_ref().unwrap(), std::slice::from_ref(&image));
        forget_particle(data, "com.example.chat", Path::new("/home/u/Chat.AppImage")).unwrap();
        assert!(!data.join("particles/com.example.chat").join(UPDATE_SOURCE_FILE).exists());
        // Its updates are still visited, to be cleaned up.
        fs::create_dir_all(versions_root(data, "com.example.chat")).unwrap();
        assert!(registered_particles(data).iter().any(|(id, l)| id == "com.example.chat" && l.as_ref().is_ok_and(|l| l.is_empty())));
        assert_ne!(versions_dir(data, "com.example.chat", &deb.source), versions_dir(data, "com.example.chat", &image.source));
    }

    #[test]
    fn a_damaged_entry_costs_only_itself() {
        let tmp = tempdir();
        let data = tmp.path();
        let (a, b) = (registration("https://a.example", "/opt/a"), registration("https://b.example", "/opt/b"));
        register_particle(data, "com.example.chat", &a).unwrap();
        register_particle(data, "com.example.chat", &b).unwrap();
        let path = data.join("particles/com.example.chat").join(UPDATE_SOURCE_FILE);
        let mut v: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        v["packages"][1].as_object_mut().unwrap().remove("version");
        fs::write(&path, v.to_string()).unwrap();
        let c = registration("https://c.example", "/opt/c");
        register_particle(data, "com.example.chat", &c).unwrap();
        assert_eq!(registered_particles(data)[0].1.as_ref().unwrap(), &[a, c]);
    }

    #[test]
    fn lists_versions_and_removes_only_unleased_ones() {
        let tmp = tempdir();
        let versions = tmp.join("versions");
        for v in ["1.10.0", "1.9.0", "1.2.0-beta.1", "junk", ".1.0.0.removing"] {
            fs::create_dir_all(versions.join(v)).unwrap();
            fs::write(versions.join(v).join("particle.json"), "{}").unwrap();
        }
        let listed: Vec<String> = particle_versions(&versions).into_iter().map(|(v, _)| v.to_string()).collect();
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
