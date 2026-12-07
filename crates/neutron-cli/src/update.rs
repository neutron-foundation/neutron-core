//! `neutron update`: brings the core store up to date from a signed release
//! channel, and the cores apps installed from their own channels from those
//! (see docs/updates.md).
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
use neutron_manager::InstalledCore;
use neutron_update::{
    allow_file_urls, apply_action, channels_in_use, collect_garbage_of, core_source, current_platform, fetch_manifest, insecure_installed, install_core,
    forget_core, plan_core_updates, record_revocations, record_source, sources_in_use, unix_now, Action, MachineId, PackageSource, PublicKey,
};
use std::path::{Path, PathBuf};

pub struct Options {
    pub channel: String,
    /// Store root to install into and keep update state in.
    pub root: PathBuf,
    /// Only report what would be done.
    pub dry_run: bool,
    /// Run by the schedule (schedule.rs): with no channel set and no app
    /// channels, there is nothing to do, which is not an error.
    pub scheduled: bool,
}

/// Where releases come from: the server's base URL and the keys trusted to
/// sign its manifests.
pub struct Source {
    pub url: String,
    pub keys: Vec<PublicKey>,
}

/// `NEUTRON_UPDATE_URL`, when set and not empty: the user's channel.
pub fn env_url() -> Option<String> {
    std::env::var("NEUTRON_UPDATE_URL").ok().filter(|u| !u.is_empty())
}

impl Source {
    /// From `NEUTRON_UPDATE_URL` and `NEUTRON_UPDATE_KEYS`; also applies
    /// `NEUTRON_UPDATE_ALLOW_FILE`.
    pub fn from_env() -> Result<Source, String> {
        let url = env_url().ok_or("NEUTRON_UPDATE_URL is not set; it names the release server")?;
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

/// Runs one update pass: the user's channel (from the environment, or
/// saved by `neutron schedule install` for a scheduled run), then every app's
/// channel that installed a core (see bootstrap.rs). Returns 0 when
/// everything succeeded and 1 when any step failed; every failure is
/// printed and later steps still run.
pub fn update(store: &Store, data_dir: &Path, options: &Options) -> Result<i32, String> {
    let apps = !sources_in_use(&store.list()).is_empty() || !neutron_update::registered_particles(data_dir).is_empty();
    let env = env_url().is_some();
    // A scheduled run has none of the user's environment, so it uses the
    // channel `neutron schedule install` saved from it.
    let saved = if options.scheduled && !env { crate::schedule::saved_channel() } else { None };
    if options.scheduled && !env && saved.is_none() && !apps {
        println!("nothing to update");
        return Ok(0);
    }
    let mut failed = false;
    if env || saved.is_some() || !apps {
        let users = match saved {
            None => Source::from_env().map(|s| (s, options.channel.clone(), options.root.clone())),
            Some(saved) => saved.and_then(|c| {
                allow_file_urls(c.allow_file);
                Source::new(c.url, c.keys.iter().map(String::as_str), "schedule.json keys").map(|s| (s, c.name, c.root))
            }),
        };
        let users = users.and_then(|(source, channel, root)| {
            let options = Options { channel, root, dry_run: options.dry_run, scheduled: options.scheduled };
            update_users_channel(store, data_dir, &source, &options)
        });
        match users {
            Ok(code) => failed |= code != 0,
            // With no app channels to run, a bad setting is the result.
            Err(e) if !apps => return Err(e),
            Err(e) => {
                eprintln!("neutron: {e}");
                failed = true;
            }
        }
    }
    if apps {
        failed |= update_app_channels(store, data_dir, options.dry_run);
    }
    Ok(failed as i32)
}

/// The installed cores that no app's channel installed: the ones the
/// user's channels manage.
fn users_cores(store: &Store) -> Vec<InstalledCore> {
    store.list().into_iter().filter(|c| core_source(c).is_none()).collect()
}

fn update_users_channel(store: &Store, data_dir: &Path, source: &Source, options: &Options) -> Result<i32, String> {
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
    for c in channels_in_use(&users_cores(store)) {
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
        // The user's channel revokes for every core, an app's too: in the
        // root it installs into, and in every root holding a core it marks
        // insecure, since each root's revoked.json covers only that root.
        let insecure = insecure_installed(&manifest, &store.list());
        if !options.dry_run {
            let mut roots = vec![options.root.clone()];
            roots.extend(insecure.iter().filter_map(|bad| bad.core.dir.parent().map(Path::to_path_buf)));
            roots.dedup();
            for root in roots.iter().enumerate().filter(|(i, r)| !roots[..*i].contains(r)).map(|(_, r)| r) {
                if let Err(e) = record_revocations(root, &manifest) {
                    eprintln!("neutron: recording revocations in {}: {e}", root.display());
                    failed = true;
                }
            }
        }
        for bad in insecure {
            let advisory = bad.advisory.map(|a| format!(": {a}")).unwrap_or_default();
            println!("insecure {}-{}{advisory}", bad.core.info.engine, bad.core.info.version);
        }
        for action in plan_core_updates(&manifest, &users_cores(store), platform, &machine) {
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
        // Apps' cores are collected with their own channels' manifests.
        match collect_garbage_of(store, &users_cores(store), data_dir, now, &manifest) {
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

/// Updates the cores apps installed from their own channels, each from the
/// channel that installed it and into the per-user store, and packaged
/// particles from their packages' channels. A channel's
/// manifest plans, revokes, rolls back, and collects garbage among only its
/// own cores. Returns whether any step failed.
fn update_app_channels(store: &Store, data_dir: &Path, dry_run: bool) -> bool {
    let Some(root) = neutron_manager::user_root() else {
        eprintln!("neutron: no per-user core store; not updating apps' cores");
        return true;
    };
    allow_file_urls(std::env::var_os("NEUTRON_UPDATE_ALLOW_FILE").is_some_and(|v| v == "1"));
    let state = root.join(".neutron-update");
    let machine = match std::fs::create_dir_all(&state).and_then(|()| MachineId::load_or_create(&state.join("machine-id"))) {
        Ok(m) => m,
        Err(e) => {
            eprintln!("neutron: {}: {e}", state.display());
            return true;
        }
    };
    let platform = current_platform();
    // Packaged particles registered for updates, from their packages'
    // channels (selfupdate.rs).
    // Under install.lock: another updater may be installing into a channel
    // directory this would remove.
    let (particles, mut failed) = match std::fs::File::create(state.join("install.lock")).and_then(|f| f.lock().map(|()| f)) {
        Ok(_lock) => crate::selfupdate::registered(data_dir, dry_run),
        Err(e) => {
            eprintln!("neutron: locking {}: {e}", state.display());
            (Vec::new(), true)
        }
    };
    let mut sources = sources_in_use(&store.list());
    for (_, r) in &particles {
        if !sources.contains(&r.source) {
            sources.push(r.source.clone());
        }
    }
    for source in sources {
        let label = format!("app channel {} at {}", source.channel, source.url);
        // One writer at a time: first starts (bootstrap.rs) take this lock
        // too, so a core is not installed or taken over mid-plan.
        let lock = std::fs::File::create(state.join("install.lock")).and_then(|f| f.lock().map(|()| f));
        let _lock = match lock {
            Ok(l) => l,
            Err(e) => {
                eprintln!("neutron: {label}: locking {}: {e}", state.display());
                failed = true;
                continue;
            }
        };
        let keys: Result<Vec<PublicKey>, _> = source.keys.iter().map(|k| PublicKey::from_hex(k)).collect();
        let (Ok(keys), true) = (keys, neutron_manager::valid_engine(&source.channel)) else {
            eprintln!("neutron: skipping {label}: bad keys or channel name in {} or a particle's {}", neutron_update::SOURCES_FILE, neutron_update::UPDATE_SOURCE_FILE);
            failed = true;
            continue;
        };
        let manifest = match fetch_manifest(&source.manifest_url(), &keys, &source.channel, unix_now(), &state.join(source.state_name())) {
            Ok(m) => m,
            Err(e) => {
                eprintln!("neutron: {label}: {e}");
                failed = true;
                continue;
            }
        };
        println!("{label}: serial {}", manifest.serial);
        failed |= crate::selfupdate::update(&source, &manifest, &particles, data_dir, &state.join("work"), dry_run);
        let own = |source: &PackageSource| -> Vec<InstalledCore> { store.list().into_iter().filter(|c| core_source(c).as_ref() == Some(source)).collect() };
        let cores = own(&source);
        for bad in insecure_installed(&manifest, &cores) {
            let advisory = bad.advisory.map(|a| format!(": {a}")).unwrap_or_default();
            println!("insecure {}-{}{advisory}", bad.core.info.engine, bad.core.info.version);
        }
        // What this channel may not touch: a version someone else installed
        // (it would replace their core), and anything any store revoked.
        let revoked: Vec<String> = store.roots.iter().flat_map(|r| neutron_manager::revoked(r)).collect();
        let installed = |name: &str| store.list().iter().any(|c| InstalledCore::dir_name(&c.info) == name);
        for action in plan_core_updates(&manifest, &cores, platform, &machine) {
            let (what, skip) = match &action {
                Action::Install(r) => {
                    let name = format!("{}-{}", r.engine, r.version);
                    let skip = if revoked.contains(&name) {
                        Some("it is revoked")
                    } else if installed(&name) {
                        Some("another channel or the user installed it")
                    } else {
                        None
                    };
                    (format!("install {name}"), skip)
                }
                Action::RollBack { remove, to } => {
                    let skip = if revoked.contains(&format!("{}-{to}", remove.info.engine)) {
                        Some("the version it falls back to is revoked")
                    } else if core_source(remove).as_ref() != Some(&source) {
                        Some("it is no longer this channel's")
                    } else {
                        None
                    };
                    (format!("remove {}-{} (falls back to {to})", remove.info.engine, remove.info.version), skip)
                }
            };
            if let Some(why) = skip {
                println!("not doing {what}: {why}");
                continue;
            }
            if dry_run {
                println!("would {what}");
                continue;
            }
            let work = state.join("work");
            let done = match &action {
                // Installed for this channel, not a channel the user chose.
                Action::Install(r) => install_core(store, &root, r, None, platform, &work)
                    .and_then(|_| Ok(record_source(&root, &format!("{}-{}", r.engine, r.version), &source)?)),
                Action::RollBack { .. } => apply_action(store, &root, &action, &source.channel, platform, &work),
            };
            match done {
                Ok(()) => println!("{what}"),
                Err(e) => {
                    eprintln!("neutron: {what}: {e}");
                    failed = true;
                }
            }
        }
        // The channel revokes nothing for others (revoked.json is shared);
        // its own insecure cores go, even with nothing to fall back to, and
        // the app's next start installs a good one.
        for bad in insecure_installed(&manifest, &own(&source)) {
            let name = InstalledCore::dir_name(&bad.core.info);
            if dry_run {
                println!("would remove insecure {name}");
                continue;
            }
            let removed = store.remove(&bad.core).and_then(|()| forget_core(bad.core.dir.parent().unwrap_or(&root), &name));
            match removed {
                Ok(()) => println!("removed insecure {name}"),
                Err(e) => {
                    eprintln!("neutron: not removing insecure {name}: {e}");
                    failed = true;
                }
            }
        }
        if dry_run {
            continue;
        }
        match collect_garbage_of(store, &own(&source), data_dir, unix_now(), &manifest) {
            Ok(report) => {
                for core in report.removed {
                    println!("removed unused {}-{}", core.info.engine, core.info.version);
                }
                for (core, e) in report.failed {
                    eprintln!("neutron: not removing {}-{}: {e}", core.info.engine, core.info.version);
                }
            }
            Err(e) => {
                eprintln!("neutron: garbage collection for {label}: {e}");
                failed = true;
            }
        }
    }
    failed
}
