//! A particle's first start on a machine: when no installed core satisfies
//! its engine (or its backend runtime), downloads one from its release
//! channel and installs it in the per-user core store, where every later
//! particle that needs it shares it.
//!
//! The channel is `NEUTRON_UPDATE_URL` and `NEUTRON_UPDATE_KEYS` when set,
//! otherwise the particle's [`CHANNEL_FILE`], which `neutron build` writes
//! into packages:
//!
//! ```json
//! { "url": "https://releases.example/neutron", "keys": ["<64 hex>"], "channel": "stable" }
//! ```

use crate::update::Source;
use neutron_launcher::particle::Particle;
use neutron_launcher::{notify_user, runtime_requirement};
use neutron_manager::{EngineRequirement, Store};
use neutron_update::{current_platform, fetch_manifest, install_core, record_revocations, select_for_requirement, unix_now, MachineId};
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

fn source_for(particle_dir: &Path) -> Result<Option<(Source, String)>, String> {
    if std::env::var_os("NEUTRON_UPDATE_URL").is_some() {
        return Ok(Some((Source::from_env()?, "stable".into())));
    }
    neutron_update::allow_file_urls(std::env::var_os("NEUTRON_UPDATE_ALLOW_FILE").is_some_and(|v| v == "1"));
    let path = particle_dir.join(CHANNEL_FILE);
    let Ok(text) = fs::read_to_string(&path) else { return Ok(None) };
    let bad = |e: String| format!("{}: {e}", path.display());
    let v: Value = serde_json::from_str(&text).map_err(|e| bad(e.to_string()))?;
    let url = v["url"].as_str().ok_or_else(|| bad("no url".into()))?;
    let keys: Vec<&str> = v["keys"].as_array().map(|a| a.iter().filter_map(Value::as_str).collect()).unwrap_or_default();
    let channel = v["channel"].as_str().unwrap_or("stable");
    if !neutron_manager::valid_engine(channel) {
        return Err(bad(format!("bad channel name {channel:?}")));
    }
    Ok(Some((Source::new(url.into(), keys, &path.display().to_string())?, channel.into())))
}

/// Installs the cores the particle needs and lacks. Without a channel it
/// does nothing, and resolving the core reports what is missing.
pub fn install_missing(particle: &Particle, store: &Store) -> Result<(), String> {
    let mut needs: Vec<Vec<EngineRequirement>> = vec![particle.engines.clone()];
    needs.extend(runtime_requirement(particle)?.map(|r| vec![r]));
    needs.retain(|reqs| store.resolve(reqs).is_none());
    if needs.is_empty() {
        return Ok(());
    }
    let Some((source, channel)) = source_for(&particle.dir)? else { return Ok(()) };

    // The per-user store, which needs no administrator rights. Per-machine
    // stores come first in the search order, so a core installed there by
    // an administrator still wins.
    let root = store.roots.last().ok_or("no core root")?;
    let state = root.join(".neutron-update");
    fs::create_dir_all(&state).map_err(|e| format!("{}: {e}", state.display()))?;
    // One install at a time: a particle started meanwhile waits here, then
    // finds the core installed.
    let lock = fs::File::create(state.join("install.lock")).map_err(|e| e.to_string())?;
    lock.lock().map_err(|e| e.to_string())?;
    needs.retain(|reqs| store.resolve(reqs).is_none());
    if needs.is_empty() {
        return Ok(());
    }

    let machine = MachineId::load_or_create(&state.join("machine-id")).map_err(|e| format!("machine ID: {e}"))?;
    let platform = current_platform();
    let manifest = fetch_manifest(&source.manifest_url(&channel), &source.keys, &channel, unix_now(), &state.join(format!("{channel}.state.json")))
        .map_err(|e| format!("release channel {channel}: {e}"))?;
    record_revocations(root, &manifest).map_err(|e| format!("recording revocations: {e}"))?;
    for reqs in needs {
        let release = reqs
            .iter()
            .find_map(|r| select_for_requirement(&manifest, r, platform, &machine))
            .ok_or_else(|| {
                let wanted: Vec<String> = reqs.iter().map(|r| format!("{} {}", r.engine, r.range)).collect();
                format!("release channel {channel} has no core for {} on {platform}", wanted.join(" or "))
            })?;
        let size = release.archives[platform].size;
        let what = format!("{} {} ({} MB)", release.engine, release.version, size.div_ceil(1_000_000));
        eprintln!("neutron: {} needs {what}; downloading it", particle.name);
        notify_user(&particle.name, &format!("Setting up {}", particle.name), &format!("Downloading {what}. {} starts when it is done.", particle.name));
        install_core(store, root, release, &channel, platform, &state.join("work"))
            .map_err(|e| format!("installing {}-{}: {e}", release.engine, release.version))?;
    }
    Ok(())
}
