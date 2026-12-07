//! Particle self-update. A packaged particle cannot be changed where it is
//! installed, so newer versions from the package's own channel (its
//! `.neutron-channel.json`) go into the per-user data directory, under
//! `neutron_update::versions_dir`, one directory per channel, and the
//! package's start runs the newest of them. `neutron update` installs them;
//! see docs/updates.md, "Particle updates".
//!
//! Each package of a particle (a `.deb` and an AppImage, or a stable and a
//! beta build) is registered on its own, by where it is installed. A
//! channel's updates stay while any installed package names that channel.
//!
//! Each installed version holds a copy of the package's channel file, put
//! there in place of the archive's own. It makes the version's first-start
//! core installs use the package's channel, and a start checks it.

use crate::bootstrap::{channel_file, package_channel, package_source, CHANNEL_FILE};
use neutron_launcher::particle::{data_dir, Particle};
use neutron_update::{
    channel_dirs, forget_gone_packages, forget_particle, install_particle, package_gone, lease_particle, particle_versions, register_particle, registered_particles, remove_particle_version,
    versions_dir, versions_root, Error, Manifest, PackageSource, ParticleLease, ParticleRegistration, UPDATE_SOURCE_FILE,
};
use semver::Version;
use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::Path;

/// The channel whose channel file an installed version holds.
fn version_source(dir: &Path) -> Option<PackageSource> {
    package_channel(dir).ok().flatten().map(|(s, name)| package_source(&s, &name))
}

/// On a packaged start: registers the package for `neutron update`, and
/// returns the newest installed update from the package's channel that is
/// newer than the package, with the lease that keeps it installed. None
/// runs the package itself. Problems are printed, never fatal.
pub fn choose(packaged: &Particle) -> Option<(Particle, ParticleLease)> {
    // Updates run as this user's code, so they must come from a directory
    // only this user can change; without HOME the data directory would be
    // relative to wherever the app was started.
    let data = data_dir();
    if !data.is_absolute() {
        return None;
    }
    // The package, to tell when it is uninstalled: the AppImage file or the
    // MSIX app's alias when there is one (the particle directory of either
    // changes from run to run), and otherwise the particle directory.
    let exe = std::env::current_exe().ok();
    let package = match crate::schedule::this_exe() {
        Ok(stable) if Some(&stable) != exe.as_ref() => stable,
        // One spelling per package, whatever path or symlink started it.
        _ => fs::canonicalize(&packaged.dir).or_else(|_| std::path::absolute(&packaged.dir)).unwrap_or_else(|_| packaged.dir.clone()),
    };
    let (source, version) = match (package_channel(&packaged.dir), Version::parse(&packaged.version)) {
        (Ok(Some((s, name))), Ok(version)) => (package_source(&s, &name), version),
        (channel, version) => {
            match (channel, version) {
                (Err(e), _) => eprintln!("neutron: not updating {}: {e}", packaged.name),
                (_, Err(_)) if packaged.dir.join(CHANNEL_FILE).is_file() => {
                    eprintln!("neutron: not updating {}: version {:?} is not a semantic version", packaged.name, packaged.version)
                }
                _ => {}
            }
            // This package no longer updates: stop `neutron update` from
            // fetching versions it never runs.
            if data.join("particles").join(&packaged.id).join(UPDATE_SOURCE_FILE).is_file() {
                if let Err(e) = forget_particle(&data, &packaged.id, &package) {
                    eprintln!("neutron: {}: {e}", packaged.name);
                }
            }
            return None;
        }
    };
    let registration = ParticleRegistration { source: source.clone(), packaged: package, version: packaged.version.clone() };
    if let Err(e) = register_particle(&data, &packaged.id, &registration) {
        eprintln!("neutron: registering {} for updates: {e}", packaged.name);
    }
    let versions = versions_dir(&data, &packaged.id, &source);
    if let Err(e) = private_dirs(&data, &packaged.id, &versions) {
        eprintln!("neutron: not running updates of {}: {e}", packaged.name);
        return None;
    }
    for (v, dir) in particle_versions(&versions).into_iter().rev() {
        if v <= version {
            break;
        }
        // Leased before its channel is checked and it is loaded, so
        // `neutron update` cannot swap it in between.
        let Ok(lease) = lease_particle(&dir) else { continue };
        if version_source(&dir).as_ref() != Some(&source) {
            continue;
        }
        match Particle::load(&dir) {
            Ok(p) if p.id == packaged.id && Version::parse(&p.version).ok() == Some(v.clone()) => {
                eprintln!("neutron: running {} {}, an update of the packaged {}", p.name, p.version, packaged.version);
                return Some((p, lease));
            }
            Ok(_) => eprintln!("neutron: skipping {}: its particle.json is not {} {v}", dir.display(), packaged.id),
            Err(e) => eprintln!("neutron: skipping {}: {e}", dir.display()),
        }
    }
    None
}

/// The version of the newest installed update of the packaged particle
/// that is newer than `running` and that a start would run, for the
/// restart prompt. Registers nothing and prints nothing.
pub fn newer(packaged: &Particle, running: &Version) -> Option<String> {
    let data = data_dir();
    let (s, name) = package_channel(&packaged.dir).ok().flatten()?;
    let source = package_source(&s, &name);
    let versions = versions_dir(&data, &packaged.id, &source);
    if !data.is_absolute() || private_dirs(&data, &packaged.id, &versions).is_err() {
        return None;
    }
    particle_versions(&versions).into_iter().rev().take_while(|(v, _)| v > running).find_map(|(v, dir)| {
        let p = Particle::load(&dir).ok()?;
        let ok = version_source(&dir).as_ref() == Some(&source) && p.id == packaged.id && Version::parse(&p.version).ok() == Some(v.clone());
        ok.then(|| v.to_string())
    })
}

/// Checks that only this user (or root) can change the directories that
/// hold particle `id`'s updates, as for the download work directory.
fn private_dirs(data: &Path, id: &str, versions: &Path) -> io::Result<()> {
    let root = versions_root(data, id);
    for dir in [data.join("particles"), data.join("particles").join(id), root, versions.to_path_buf()] {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let Ok(meta) = fs::metadata(&dir) else { continue };
            // SAFETY: geteuid has no preconditions.
            let me = unsafe { libc::geteuid() };
            if (meta.uid() != me && meta.uid() != 0) || meta.mode() & 0o022 != 0 {
                return Err(io::Error::new(io::ErrorKind::PermissionDenied, format!("{} must be owned by this user and not writable by others", dir.display())));
            }
        }
        #[cfg(not(unix))]
        let _ = dir;
    }
    Ok(())
}

/// Removes what interrupted installs and removals left in `dir` (dot
/// names), once they are older than any install could run.
fn sweep(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let dot = entry.file_name().to_string_lossy().starts_with('.');
        let old = entry.metadata().and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok()).is_some_and(|age| age.as_secs() > 2 * 60 * 60);
        if dot && old {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
}

/// The installed packages of registered particles, for `neutron update`,
/// which holds `install.lock` meanwhile, so no other updater installs into
/// a channel directory this removes. A package that is gone is forgotten,
/// and the updates of a channel that no installed package names any more
/// are removed, but never one in use, and the channel directory only once
/// it is empty. Returns the packages as (particle ID, registration), and
/// whether anything failed.
pub fn registered(data: &Path, dry_run: bool) -> (Vec<(String, ParticleRegistration)>, bool) {
    let mut failed = false;
    let mut out = Vec::new();
    for (id, list) in registered_particles(data) {
        if let Err(e) = list {
            eprintln!("neutron: particle {id}: {UPDATE_SOURCE_FILE}: {e}");
            failed = true;
            continue;
        }
        let live: Vec<ParticleRegistration> = if dry_run {
            let (live, gone): (Vec<_>, Vec<_>) = list.unwrap_or_default().into_iter().partition(|r| !package_gone(&r.packaged));
            for r in gone {
                println!("would forget {id} at {}: it is gone", r.packaged.display());
            }
            live
        } else {
            // Checked under the registration lock, so a start that
            // registers meanwhile is kept.
            if let Err(e) = forget_gone_packages(data, &id) {
                eprintln!("neutron: particle {id}: {e}");
                failed = true;
                continue;
            }
            match registered_particles(data).into_iter().find(|(i, _)| *i == id) {
                Some((_, Ok(l))) => l,
                None => Vec::new(),
                Some((_, Err(e))) => {
                    eprintln!("neutron: particle {id}: {UPDATE_SOURCE_FILE}: {e}");
                    failed = true;
                    continue;
                }
            }
        };
        for (name, dir) in channel_dirs(data, &id) {
            if live.iter().any(|r| r.source.id() == name) {
                continue;
            }
            if dry_run {
                println!("would remove the updates of {id} from channel {name}: no installed package names it");
                continue;
            }
            for (v, version) in particle_versions(&dir) {
                if let Err(e) = remove_particle_version(&version) {
                    eprintln!("neutron: not removing particle {id} {v}: {e}");
                    failed |= e.kind() != io::ErrorKind::ResourceBusy;
                }
            }
            // A version still in use keeps the directory until next time.
            sweep(&dir);
            if fs::remove_dir(&dir).is_ok() {
                println!("removed the updates of {id} from channel {name}: no installed package names it");
            }
        }
        if !dry_run {
            // Removes it only when empty.
            let _ = fs::remove_dir(versions_root(data, &id));
        }
        out.extend(live.into_iter().map(|r| (id.clone(), r)));
    }
    (out, failed)
}

/// Installs the newer versions `manifest` (from `source`) offers of the
/// particles with a package on `source`, and removes their versions from
/// it that will not run again. Returns whether anything failed.
pub fn update(source: &PackageSource, manifest: &Manifest, particles: &[(String, ParticleRegistration)], data: &Path, work: &Path, dry_run: bool) -> bool {
    let mut failed = false;
    // The oldest package version on this channel: an update newer than it
    // runs for that package.
    let mut oldest: BTreeMap<&str, Version> = BTreeMap::new();
    for (id, r) in particles.iter().filter(|(_, r)| &r.source == source) {
        match Version::parse(&r.version) {
            Ok(v) => {
                let e = oldest.entry(id.as_str()).or_insert_with(|| v.clone());
                if v < *e {
                    *e = v;
                }
            }
            Err(_) => {
                eprintln!("neutron: particle {id}: version {:?} is not a semantic version", r.version);
                failed = true;
            }
        }
    }
    for (id, packaged) in oldest {
        let versions = versions_dir(data, id, source);
        sweep(&versions);
        let mut newest = particle_versions(&versions).into_iter().map(|(v, _)| v).rfind(|v| *v > packaged);
        if let Some(release) = manifest.particles.iter().find(|p| p.id == id) {
            match Version::parse(&release.version) {
                Err(_) => {
                    eprintln!("neutron: particle {id}: release version {:?} is not a semantic version", release.version);
                    failed = true;
                }
                Ok(v) if v > *newest.as_ref().unwrap_or(&packaged) => {
                    let what = format!("install particle {id} {}", release.version);
                    if dry_run {
                        println!("would {what}");
                    } else {
                        let dest = versions.join(&release.version);
                        // A directory by that name is older than every
                        // package (or it would be `newest`): it makes way.
                        let cleared = match fs::symlink_metadata(&dest) {
                            Ok(_) => remove_particle_version(&dest),
                            Err(_) => Ok(()),
                        };
                        let done = cleared.map_err(Error::from).and_then(|()| install_particle(release, &dest, work, |dir| prepare(dir, id, source)));
                        match done {
                            Ok(()) => {
                                println!("{what}");
                                newest = Some(v);
                            }
                            Err(e) => {
                                eprintln!("neutron: {what}: {e}");
                                failed = true;
                            }
                        }
                    }
                }
                Ok(_) => {}
            }
        }
        if dry_run {
            continue;
        }
        // Only the newest update stays. Older ones and ones every package
        // has caught up with never run again; one in use is retried next
        // time.
        for (v, dir) in particle_versions(&versions) {
            if Some(&v) == newest.as_ref() {
                continue;
            }
            match remove_particle_version(&dir) {
                Ok(()) => println!("removed particle {id} {v}"),
                Err(e) if e.kind() == io::ErrorKind::ResourceBusy => eprintln!("neutron: not removing particle {id} {v}: {e}"),
                Err(e) => {
                    eprintln!("neutron: not removing particle {id} {v}: {e}");
                    failed = true;
                }
            }
        }
    }
    failed
}

/// Gives a downloaded version the package's channel file, replacing
/// whatever the archive put there, and checks that it loads as particle
/// `id`.
fn prepare(dir: &Path, id: &str, source: &PackageSource) -> Result<(), Error> {
    let path = dir.join(CHANNEL_FILE);
    match fs::symlink_metadata(&path) {
        Ok(m) if m.is_dir() => fs::remove_dir_all(&path)?,
        Ok(_) => fs::remove_file(&path)?,
        Err(_) => {}
    }
    let mut file = fs::OpenOptions::new().write(true).create_new(true).open(&path)?;
    io::Write::write_all(&mut file, channel_file(&source.url, &source.keys, &source.channel).as_bytes())?;
    let particle = Particle::load(dir).map_err(Error::ContentMismatch)?;
    if particle.id != id {
        return Err(Error::ContentMismatch(format!("particle.json id is not {id:?}")));
    }
    Ok(())
}
