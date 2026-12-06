//! Particle self-update. A packaged particle cannot be changed where it is
//! installed, so newer versions from the package's own channel (its
//! `.neutron-channel.json`) go into the per-user data directory
//! (`neutron_update::versions_dir`), and the package's start runs the
//! newest of them. `neutron update` installs them; see docs/updates.md,
//! "Particle updates".
//!
//! Each installed version holds a copy of the package's channel file, put
//! there in place of the archive's own. It marks which channel installed
//! it, and makes the version's first-start core installs use the package's
//! channel.

use crate::bootstrap::{channel_file, package_channel, package_source, CHANNEL_FILE};
use neutron_launcher::particle::{data_dir, Particle};
use neutron_update::{
    forget_particle, install_particle, lease_particle, particle_versions, register_particle, registered_particles, remove_particle_version, versions_dir,
    Error, Manifest, PackageSource, ParticleLease, ParticleRegistration, UPDATE_SOURCE_FILE,
};
use semver::Version;
use std::fs;
use std::io;
use std::path::Path;

/// The channel whose channel file an installed version holds.
fn version_source(dir: &Path) -> Option<PackageSource> {
    package_channel(dir).ok().flatten().map(|(s, name)| package_source(&s, &name))
}

/// On a packaged start: registers the package for `neutron update`, and
/// returns the particle to run with the lease that keeps it installed: the
/// newest installed update from the package's channel that is newer than
/// the package, or the package itself. Problems are printed, never fatal.
pub fn choose(packaged: Particle) -> (Particle, Option<ParticleLease>) {
    let source = match package_channel(&packaged.dir) {
        Ok(Some((s, name))) => package_source(&s, &name),
        Ok(None) => return (packaged, None),
        Err(e) => {
            eprintln!("neutron: not updating {}: {e}", packaged.name);
            return (packaged, None);
        }
    };
    let Ok(version) = Version::parse(&packaged.version) else {
        eprintln!("neutron: not updating {}: version {:?} is not a semantic version", packaged.name, packaged.version);
        return (packaged, None);
    };
    // The package, to tell when it is uninstalled: the AppImage file or the
    // MSIX app's alias when there is one (the particle directory of either
    // changes from run to run), and otherwise the particle directory.
    let exe = std::env::current_exe().ok();
    let package = match crate::schedule::this_exe() {
        Ok(stable) if Some(&stable) != exe.as_ref() => stable,
        _ => std::path::absolute(&packaged.dir).unwrap_or_else(|_| packaged.dir.clone()),
    };
    let data = data_dir();
    let registration = ParticleRegistration { source: source.clone(), packaged: package, version: packaged.version.clone() };
    if let Err(e) = register_particle(&data, &packaged.id, &registration) {
        eprintln!("neutron: registering {} for updates: {e}", packaged.name);
    }
    for (v, dir) in particle_versions(&data, &packaged.id).into_iter().rev() {
        if v <= version {
            break;
        }
        if version_source(&dir).as_ref() != Some(&source) {
            continue;
        }
        // Leased before it is loaded, so `neutron update` cannot remove it
        // in between.
        let Ok(lease) = lease_particle(&dir) else { continue };
        match Particle::load(&dir) {
            Ok(p) if p.id == packaged.id && Version::parse(&p.version).ok() == Some(v.clone()) => {
                eprintln!("neutron: running {} {}, an update of the packaged {}", p.name, p.version, packaged.version);
                return (p, Some(lease));
            }
            Ok(_) => eprintln!("neutron: skipping {}: its particle.json is not {} {v}", dir.display(), packaged.id),
            Err(e) => eprintln!("neutron: skipping {}: {e}", dir.display()),
        }
    }
    (packaged, None)
}

/// The registered particles, for `neutron update`. The updates of a
/// particle whose package is gone are removed with its registration.
/// Returns them, and whether anything failed.
pub fn registered(data: &Path, dry_run: bool) -> (Vec<(String, ParticleRegistration)>, bool) {
    let mut failed = false;
    let mut out = Vec::new();
    for (id, registration) in registered_particles(data) {
        let registration = match registration {
            Ok(r) => r,
            Err(e) => {
                eprintln!("neutron: particle {id}: {UPDATE_SOURCE_FILE}: {e}");
                failed = true;
                continue;
            }
        };
        if fs::symlink_metadata(&registration.packaged).is_ok() {
            out.push((id, registration));
            continue;
        }
        if dry_run {
            println!("would remove the updates of {id}: {} is gone", registration.packaged.display());
            continue;
        }
        let mut removed = true;
        for (v, dir) in particle_versions(data, &id) {
            if let Err(e) = remove_particle_version(&dir) {
                eprintln!("neutron: not removing particle {id} {v}: {e}");
                removed = false;
            }
        }
        // Kept while a version is in use, so the next run tries again.
        if removed {
            match forget_particle(data, &id) {
                Ok(()) => println!("removed the updates of {id}: {} is gone", registration.packaged.display()),
                Err(e) => {
                    eprintln!("neutron: particle {id}: {e}");
                    failed = true;
                }
            }
        }
    }
    (out, failed)
}

/// Installs the newer versions `manifest` (from `source`) offers of the
/// particles registered with `source`, and removes their versions that
/// will not run again. Returns whether anything failed.
pub fn update(source: &PackageSource, manifest: &Manifest, particles: &[(String, ParticleRegistration)], data: &Path, work: &Path, dry_run: bool) -> bool {
    let mut failed = false;
    for (id, registration) in particles.iter().filter(|(_, r)| &r.source == source) {
        let Ok(packaged) = Version::parse(&registration.version) else {
            eprintln!("neutron: particle {id}: version {:?} is not a semantic version", registration.version);
            failed = true;
            continue;
        };
        let ours = |dir: &Path| version_source(dir).as_ref() == Some(source);
        let mut newest = particle_versions(data, id).into_iter().filter(|(v, dir)| *v > packaged && ours(dir)).map(|(v, _)| v).next_back();
        if let Some(release) = manifest.particles.iter().find(|p| &p.id == id) {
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
                        let dest = versions_dir(data, id).join(&release.version);
                        // A directory by that name is not one this channel
                        // installed (or it would be `newest`): it makes way.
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
        // Only the newest update stays. Older ones, ones the package has
        // caught up with, and other channels' never run again; one in use
        // is retried next time.
        for (v, dir) in particle_versions(data, id) {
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

/// Checks a downloaded version and gives it the package's channel file.
fn prepare(dir: &Path, id: &str, source: &PackageSource) -> Result<(), Error> {
    let particle = Particle::load(dir).map_err(Error::ContentMismatch)?;
    if particle.id != id {
        return Err(Error::ContentMismatch(format!("particle.json id is not {id:?}")));
    }
    fs::write(dir.join(CHANNEL_FILE), channel_file(&source.url, &source.keys, &source.channel))?;
    Ok(())
}
