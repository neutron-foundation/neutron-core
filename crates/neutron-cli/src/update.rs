//! `neutron update`: brings the core store up to date from a signed release
//! channel (see docs/updates.md).
//!
//! There is no official release server or signing key yet, so the channel
//! comes from the environment:
//!
//! - `NEUTRON_UPDATE_URL`: base URL; channel `<c>` is `<base>/<c>.json` and
//!   `<base>/<c>.json.sig`.
//! - `NEUTRON_UPDATE_KEYS`: trusted Ed25519 public keys, hex, separated by
//!   commas.
//! - `NEUTRON_UPDATE_ALLOW_FILE=1`: accept `file://` URLs (local mirrors and
//!   tests).

use neutron_manager::Store;
use neutron_update::{
    allow_file_urls, apply_action, channels_in_use, collect_garbage, current_platform, fetch_manifest, insecure_installed,
    plan_core_updates, record_revocations, unix_now, Action, MachineId, PublicKey,
};
use std::path::{Path, PathBuf};

pub struct Options {
    pub channel: String,
    /// Store root to install into and keep update state in.
    pub root: PathBuf,
    /// Only report what would be done.
    pub dry_run: bool,
}

/// Where releases come from: the server's base URL and the keys trusted to
/// sign its manifests.
pub struct Source {
    pub url: String,
    pub keys: Vec<PublicKey>,
}

impl Source {
    /// From `NEUTRON_UPDATE_URL` and `NEUTRON_UPDATE_KEYS`; also applies
    /// `NEUTRON_UPDATE_ALLOW_FILE`.
    pub fn from_env() -> Result<Source, String> {
        let url = std::env::var("NEUTRON_UPDATE_URL").map_err(|_| "NEUTRON_UPDATE_URL is not set; it names the release server")?;
        let keys = std::env::var("NEUTRON_UPDATE_KEYS").map_err(|_| "NEUTRON_UPDATE_KEYS is not set; it lists the trusted public keys")?;
        allow_file_urls(std::env::var_os("NEUTRON_UPDATE_ALLOW_FILE").is_some_and(|v| v == "1"));
        Source::new(url, keys.split(','), "NEUTRON_UPDATE_KEYS")
    }

    /// Parses hex keys; `what` names their origin in errors.
    pub fn new<'a>(url: String, keys: impl IntoIterator<Item = &'a str>, what: &str) -> Result<Source, String> {
        let keys = keys
            .into_iter()
            .map(str::trim)
            .filter(|k| !k.is_empty())
            .map(|k| PublicKey::from_hex(k).map_err(|e| format!("{what}: {e}")))
            .collect::<Result<Vec<_>, _>>()?;
        if keys.is_empty() {
            return Err(format!("{what} has no keys"));
        }
        Ok(Source { url, keys })
    }

    pub fn manifest_url(&self, channel: &str) -> String {
        format!("{}/{channel}.json", self.url.trim_end_matches('/'))
    }
}

/// Runs one update pass. Returns 0 when everything succeeded and 1 when any
/// step failed; every failure is printed and later steps still run.
pub fn update(store: &Store, data_dir: &Path, options: &Options) -> Result<i32, String> {
    let source = Source::from_env()?;
    if !neutron_manager::valid_engine(&options.channel) {
        return Err(format!("bad channel name {:?}", options.channel));
    }

    // Update state lives beside the store it governs, so the per-machine
    // store's state is as protected as its cores. list() skips dot names.
    let state = options.root.join(".neutron-update");
    std::fs::create_dir_all(&state).map_err(|e| format!("{}: {e}", state.display()))?;
    let machine = MachineId::load_or_create(&state.join("machine-id")).map_err(|e| format!("machine ID: {e}"))?;
    let platform = current_platform();
    let now = unix_now();

    // The chosen channel first, then any channel an installed core came
    // from, so cores from a channel the user left are still updated and
    // revoked by it.
    let mut channels = vec![options.channel.clone()];
    for c in channels_in_use(&store.list()) {
        if !channels.contains(&c) {
            channels.push(c);
        }
    }

    let mut failed = false;
    let mut main_manifest = None;
    for channel in &channels {
        if !neutron_manager::valid_engine(channel) {
            eprintln!("neutron: skipping channel {channel:?}: bad name in channels.json");
            failed = true;
            continue;
        }
        let manifest = match fetch_manifest(&source.manifest_url(channel), &source.keys, channel, now, &state.join(format!("{channel}.state.json"))) {
            Ok(m) => m,
            Err(e) => {
                eprintln!("neutron: channel {channel}: {e}");
                failed = true;
                continue;
            }
        };
        println!("channel {channel}: serial {}", manifest.serial);
        if !options.dry_run {
            if let Err(e) = record_revocations(&options.root, &manifest) {
                eprintln!("neutron: recording revocations: {e}");
                failed = true;
            }
        }
        for bad in insecure_installed(&manifest, &store.list()) {
            let advisory = bad.advisory.map(|a| format!(": {a}")).unwrap_or_default();
            println!("insecure {}-{}{advisory}", bad.core.info.engine, bad.core.info.version);
        }
        for action in plan_core_updates(&manifest, &store.list(), platform, &machine) {
            let label = match &action {
                Action::Install(r) => format!("install {}-{}", r.engine, r.version),
                Action::RollBack { remove, to } => format!("remove {}-{} (falls back to {to})", remove.info.engine, remove.info.version),
            };
            if options.dry_run {
                println!("would {label}");
                continue;
            }
            match apply_action(store, &options.root, &action, channel, platform, &state.join("work")) {
                Ok(()) => println!("{label}"),
                Err(e) => {
                    eprintln!("neutron: {label}: {e}");
                    failed = true;
                }
            }
        }
        if channel == &options.channel {
            main_manifest = Some(manifest);
        }
    }

    // Collection needs a verified manifest, so it is skipped when the
    // chosen channel could not be fetched.
    if let (Some(manifest), false) = (main_manifest, options.dry_run) {
        match collect_garbage(store, data_dir, now, &manifest) {
            Ok(report) => {
                for core in report.removed {
                    println!("removed unused {}-{}", core.info.engine, core.info.version);
                }
                for (core, e) in report.failed {
                    // A core in use by a running particle is retried next time.
                    eprintln!("neutron: not removing {}-{}: {e}", core.info.engine, core.info.version);
                }
            }
            Err(e) => {
                eprintln!("neutron: garbage collection: {e}");
                failed = true;
            }
        }
    }
    Ok(failed as i32)
}
