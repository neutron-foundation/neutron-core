//! A particle's first start on a machine: when no installed core satisfies
//! its engine (or its backend runtime), downloads one from a release channel
//! and installs it in the per-user core store, where every later particle
//! that needs it shares it.
//!
//! The channel is `NEUTRON_UPDATE_URL` and `NEUTRON_UPDATE_KEYS` when set.
//! Otherwise, for a particle that came in a package (`neutron run
//! --install-cores`, which packaged apps use), it is the particle's
//! [`CHANNEL_FILE`], which `neutron build` writes:
//!
//! ```json
//! { "url": "https://releases.example/neutron", "keys": ["<64 hex>"], "channel": "stable" }
//! ```
//!
//! A package's channel speaks only for its own installs: its manifests
//! revoke nothing machine-wide, and its anti-rollback state is kept apart
//! from every other channel's. The cores it installs are recorded with it
//! (`neutron_update::record_source`), so `neutron update` keeps them
//! updated from it.
//!
//! The download shows a progress window (`neutron_launcher::progress`);
//! closing it cancels the start.

use crate::update::Source;
use neutron_launcher::particle::Particle;
use neutron_launcher::{notify_user, progress, runtime_requirement};
use neutron_manager::{EngineRequirement, Store};
use neutron_update::{
    current_platform, fetch_manifest, install_core_with, record_revocations, record_source, select_for_requirement, unix_now, Error, MachineId, PackageSource,
};
use serde_json::{json, Value};
use std::fs;
use std::path::Path;

/// The release channel a packaged particle installs missing cores from,
/// in its directory.
pub const CHANNEL_FILE: &str = ".neutron-channel.json";

/// The contents of [`CHANNEL_FILE`].
pub fn channel_file(url: &str, keys: &[String], channel: &str) -> String {
    json!({ "url": url, "keys": keys, "channel": channel }).to_string()
}

struct Channel {
    source: Source,
    name: String,
    /// From the environment, which the user set: its manifests may revoke
    /// cores machine-wide, and its cores are recorded as from its channel.
    trusted: bool,
}

impl Channel {
    fn package_source(&self) -> PackageSource {
        package_source(&self.source, &self.name)
    }
}

fn channel_for(particle_dir: &Path, package: bool) -> Result<Option<Channel>, String> {
    if crate::update::env_url().is_some() {
        return Ok(Some(Channel { source: Source::from_env()?, name: "stable".into(), trusted: true }));
    }
    if !package {
        return Ok(None);
    }
    Ok(package_channel(particle_dir)?.map(|(source, name)| Channel { source, name, trusted: false }))
}

/// The channel in a packaged particle's [`CHANNEL_FILE`], if it has one.
pub fn package_channel(particle_dir: &Path) -> Result<Option<(Source, String)>, String> {
    let path = particle_dir.join(CHANNEL_FILE);
    if !path.is_file() {
        return Ok(None);
    }
    neutron_update::allow_file_urls(std::env::var_os("NEUTRON_UPDATE_ALLOW_FILE").is_some_and(|v| v == "1"));
    let bad = |e: String| format!("{}: {e}", path.display());
    let text = fs::read_to_string(&path).map_err(|e| bad(e.to_string()))?;
    let v: Value = serde_json::from_str(&text).map_err(|e| bad(e.to_string()))?;
    let url = v["url"].as_str().ok_or_else(|| bad("no url".into()))?;
    let keys: Vec<&str> = v["keys"].as_array().map(|a| a.iter().filter_map(Value::as_str).collect()).unwrap_or_default();
    let name = v["channel"].as_str().unwrap_or("stable");
    if !neutron_manager::valid_engine(name) {
        return Err(bad(format!("bad channel name {name:?}")));
    }
    let source = Source::new(url.into(), keys, &path.display().to_string())?;
    Ok(Some((source, name.into())))
}

/// The [`PackageSource`] of a channel file's contents.
pub fn package_source(source: &Source, name: &str) -> PackageSource {
    PackageSource::new(source.url.clone(), source.keys.iter().map(|k| k.to_hex()), name.to_owned())
}

/// Installs the cores the particle needs and lacks. Without a channel, or
/// without a per-user store, it does nothing, and resolving the core
/// reports what is missing. `package` allows the particle's own channel.
pub fn install_missing(particle: &Particle, store: &Store, package: bool) -> Result<(), String> {
    let mut needs: Vec<Vec<EngineRequirement>> = vec![particle.engines.clone()];
    needs.extend(runtime_requirement(particle)?.map(|r| vec![r]));
    needs.retain(|reqs| store.resolve(reqs).is_none());
    if needs.is_empty() {
        return Ok(());
    }
    let Some(channel) = channel_for(&particle.dir, package)? else { return Ok(()) };
    // The per-user store needs no administrator rights. Per-machine stores
    // come first in the search order, so a core installed there by an
    // administrator still wins.
    let Some(root) = neutron_manager::user_root().filter(|r| store.roots.contains(r)) else { return Ok(()) };
    let state = root.join(".neutron-update");
    fs::create_dir_all(&state).map_err(|e| format!("{}: {e}", state.display()))?;

    // One first-start install at a time: a particle started meanwhile waits
    // here, then finds the core installed.
    let lock = fs::File::create(state.join("install.lock")).map_err(|e| e.to_string())?;
    if let Err(fs::TryLockError::WouldBlock) = lock.try_lock() {
        eprintln!("neutron: waiting for another particle's core download");
        notify_user(&particle.name, &particle.id, &format!("Setting up {}", particle.name), "Waiting for another app's download to finish.");
        lock.lock().map_err(|e| e.to_string())?;
    }
    sweep_stale_work(&state.join("work"));
    needs.retain(|reqs| store.resolve(reqs).is_none());
    if needs.is_empty() {
        return Ok(());
    }

    let machine = MachineId::load_or_create(&state.join("machine-id")).map_err(|e| format!("machine ID: {e}"))?;
    let platform = current_platform();
    let name = &channel.name;
    let source = channel.package_source();
    let manifest = fetch_manifest(&source.manifest_url(), &channel.source.keys, name, unix_now(), &state.join(source.state_name()))
        .map_err(|e| format!("release channel {name}: {e}"))?;
    if channel.trusted {
        record_revocations(&root, &manifest).map_err(|e| format!("recording revocations: {e}"))?;
    }
    // Never install a release any store has revoked, whoever signed this
    // manifest.
    let revoked: Vec<String> = store.roots.iter().flat_map(|r| neutron_manager::revoked(r)).collect();
    let mut releases = Vec::new();
    for reqs in needs {
        let release = reqs
            .iter()
            .find_map(|r| select_for_requirement(&manifest, r, &revoked, platform, &machine))
            .ok_or_else(|| {
                let wanted: Vec<String> = reqs.iter().map(|r| format!("{} {}", r.engine, r.range)).collect();
                format!("release channel {name} has no core for {} on {platform}", wanted.join(" or "))
            })?;
        releases.push(release);
    }

    let title = format!("Setting up {}", particle.name);
    let mb = |bytes: u64| bytes.div_ceil(1_000_000);
    if !progress::available() {
        let what: Vec<String> = releases.iter().map(|r| format!("{} {} ({} MB)", r.engine, r.version, mb(r.archives[platform].size))).collect();
        notify_user(&particle.name, &particle.id, &title, &format!("Downloading {}. {} starts when it is done.", what.join(" and "), particle.name));
    }
    progress::run(&title, |window| {
        for release in releases {
            let what = format!("{} {}", release.engine, release.version);
            eprintln!("neutron: {} needs {what} ({} MB); downloading it", particle.name, mb(release.archives[platform].size));
            window.set(0, 1);
            window.set_text(&format!("Downloading {what}"));
            let mut report = |done: u64, total: u64| {
                window.set(done, total);
                if done < total {
                    window.set_text(&format!("Downloading {what}: {} of {} MB", done / 1_000_000, mb(total)));
                } else {
                    window.set_text(&format!("Installing {what}"));
                }
                !window.cancelled()
            };
            let recorded = channel.trusted.then_some(name.as_str());
            match install_core_with(store, &root, release, recorded, platform, &state.join("work"), &mut report) {
                Ok(_) => {}
                Err(Error::Cancelled) => return Err(format!("{} was not started: the download of {what} was cancelled", particle.name)),
                Err(e) => return Err(format!("installing {}-{}: {e}", release.engine, release.version)),
            }
            if !channel.trusted {
                record_source(&root, &format!("{}-{}", release.engine, release.version), &source).map_err(|e| format!("recording where {what} came from: {e}"))?;
            }
            // Closed while verifying or installing: the core stays, for
            // the next start, but this one does not go on.
            if window.cancelled() {
                return Err(format!("{} was not started: the window was closed", particle.name));
            }
        }
        Ok(())
    })
}

/// Removes what an install that was killed (such as after a cancelled,
/// stalled download) left in the work directory. Only entries older than
/// any download may run, so a running `neutron update`'s are left alone.
fn sweep_stale_work(work: &Path) {
    let Ok(entries) = fs::read_dir(work) else { return };
    for entry in entries.flatten() {
        let old = entry.metadata().and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok()).is_some_and(|age| age.as_secs() > 2 * 60 * 60);
        if old {
            let path = entry.path();
            let _ = if path.is_dir() { fs::remove_dir_all(&path) } else { fs::remove_file(&path) };
        }
    }
}
