//! Which cores particles use, and garbage collection of the rest.

use crate::manifest::Manifest;
use crate::{write_atomic, Error, Result};
use neutron_manager::{CoreInfo, EngineVersion, InstalledCore, Store};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// Cores unused for this long (14 days, in seconds) may be collected.
pub const GC_AGE: u64 = 14 * 24 * 60 * 60;

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct UsageFile {
    /// The core the particle used most recently.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last: Option<UsedCore>,
    /// Last use in Unix seconds, keyed by core directory name
    /// (`<engine>-<version>`). Entries older than [`GC_AGE`] are dropped.
    #[serde(default)]
    cores: BTreeMap<String, u64>,
}

#[derive(Debug, Serialize, Deserialize)]
struct UsedCore {
    engine: String,
    version: String,
}

/// `<data_dir>/particles/<id>/core-usage.json`.
pub fn usage_file(data_dir: &Path, particle_id: &str) -> Result<PathBuf> {
    if !valid_id(particle_id) {
        return Err(Error::InvalidParticleId(particle_id.into()));
    }
    Ok(data_dir.join("particles").join(particle_id).join("core-usage.json"))
}

/// Records that `particle_id` used `core` at `now`. Call it each time the
/// launcher starts a particle on a core.
pub fn record_use(data_dir: &Path, particle_id: &str, core: &CoreInfo, now: u64) -> Result<()> {
    let path = usage_file(data_dir, particle_id)?;
    let mut usage: UsageFile = fs::read(&path).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
    usage.cores.retain(|_, t| now.saturating_sub(*t) < GC_AGE);
    usage.cores.insert(InstalledCore::dir_name(core), now);
    usage.last = Some(UsedCore { engine: core.engine.clone(), version: core.version.clone() });
    if let Some(dir) = path.parent() {
        crate::create_private_dir(dir)?;
    }
    write_atomic(&path, &serde_json::to_vec_pretty(&usage).expect("usage serializes"))?;
    Ok(())
}

/// The latest use of each core directory name across all particles under
/// `data_dir`. A particle directory without a usage file is skipped; one
/// whose usage file cannot be read or parsed is an error, so garbage
/// collection never treats an unknown use as no use.
pub fn read_usage(data_dir: &Path) -> io::Result<HashMap<String, u64>> {
    let mut out: HashMap<String, u64> = HashMap::new();
    let entries = match fs::read_dir(data_dir.join("particles")) {
        Ok(e) => e,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(out),
        Err(e) => return Err(e),
    };
    for entry in entries.flatten() {
        let path = entry.path().join("core-usage.json");
        let bytes = match fs::read(&path) {
            Ok(b) => b,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(io::Error::new(e.kind(), format!("{}: {e}", path.display()))),
        };
        let usage = serde_json::from_slice::<UsageFile>(&bytes)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("{}: {e}", path.display())))?;
        for (name, t) in usage.cores {
            let slot = out.entry(name).or_insert(0);
            *slot = (*slot).max(t);
        }
    }
    Ok(out)
}

/// Installed cores that may be removed: not used within `max_age` by any
/// particle, not the newest installed version of their engine's major
/// version, and not the rollback version (the newest older one in that
/// major that `manifest`, if given, does not mark insecure or halted).
pub fn gc_candidates(installed: &[InstalledCore], usage: &HashMap<String, u64>, now: u64, max_age: u64, manifest: Option<&Manifest>) -> Vec<InstalledCore> {
    let version = |c: &InstalledCore| EngineVersion::parse(&c.info.version);
    let key = |c: &InstalledCore| (c.info.engine.clone(), version(c).map(|v| v.0[0]));
    // Also pulled: cores in the store's revocation list, which records
    // revocations from every channel, not only `manifest`'s.
    let pulled = |c: &InstalledCore| {
        Store::is_revoked(c)
            || manifest.is_some_and(|m| {
            m.cores
                .iter()
                .any(|r| r.engine == c.info.engine && EngineVersion::parse(&r.version) == version(c) && (r.insecure || r.rollout == 0))
        })
    };
    let mut newest: HashMap<_, EngineVersion> = HashMap::new();
    for c in installed {
        let Some(v) = version(c) else { continue };
        let slot = newest.entry(key(c)).or_insert_with(|| v.clone());
        if v > *slot {
            *slot = v;
        }
    }
    let mut rollback: HashMap<_, EngineVersion> = HashMap::new();
    for c in installed {
        let Some(v) = version(c) else { continue };
        if v < newest[&key(c)] && !pulled(c) {
            let slot = rollback.entry(key(c)).or_insert_with(|| v.clone());
            if v > *slot {
                *slot = v;
            }
        }
    }
    installed
        .iter()
        .filter(|c| {
            let Some(v) = version(c) else { return false };
            // A use more than a day in the future is ignored, so a bogus
            // timestamp cannot pin a core forever.
            let recently_used = usage
                .get(&InstalledCore::dir_name(&c.info))
                .is_some_and(|t| *t <= now.saturating_add(24 * 60 * 60) && now.saturating_sub(*t) < max_age);
            !recently_used && newest.get(&key(c)) != Some(&v) && rollback.get(&key(c)) != Some(&v)
        })
        .cloned()
        .collect()
}

#[derive(Debug, Default)]
pub struct GcReport {
    pub removed: Vec<InstalledCore>,
    /// Cores that could not be removed, for example because they are in the
    /// per-machine store and the caller is not an administrator.
    pub failed: Vec<(InstalledCore, io::Error)>,
}

/// Removes every [`gc_candidates`] core (with [`GC_AGE`]) from the store.
/// Needs a verified manifest: without one an insecure core could be kept as
/// the rollback copy while the only good one is removed.
pub fn collect_garbage(store: &Store, data_dir: &Path, now: u64, manifest: &Manifest) -> io::Result<GcReport> {
    collect_garbage_of(store, &store.list(), data_dir, now, manifest)
}

/// [`collect_garbage`] among `cores` only, the ones `manifest`'s channel
/// manages: the newest and rollback versions are judged among them alone.
pub fn collect_garbage_of(store: &Store, cores: &[InstalledCore], data_dir: &Path, now: u64, manifest: &Manifest) -> io::Result<GcReport> {
    let usage = read_usage(data_dir)?;
    let mut report = GcReport::default();
    for core in gc_candidates(cores, &usage, now, GC_AGE, Some(manifest)) {
        match store.remove(&core).and_then(|()| crate::sources::forget_core_of(&core)) {
            Ok(()) => report.removed.push(core),
            Err(e) => report.failed.push((core, e)),
        }
    }
    Ok(report)
}

/// Same rule as the launcher's particle IDs: reverse-DNS, at least two
/// parts of ASCII letters, digits, `-`, and `_`.
pub(crate) fn valid_id(id: &str) -> bool {
    let parts: Vec<&str> = id.split('.').collect();
    parts.len() >= 2
        && id.len() <= 128
        && parts.iter().all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::*;

    const DAY: u64 = 24 * 60 * 60;
    const NOW: u64 = 1_800_000_000;

    fn info(engine: &str, version: &str) -> CoreInfo {
        CoreInfo { engine: engine.into(), version: version.into(), host: "host".into(), ..Default::default() }
    }

    fn install(tmp: &Tmp, store: &Store, engine: &str, version: &str) -> InstalledCore {
        let d = tmp.join(format!("src-{engine}-{version}"));
        fs::create_dir_all(&d).unwrap();
        fs::write(d.join("host"), "x").unwrap();
        fs::write(d.join("core.json"), serde_json::to_vec(&info(engine, version)).unwrap()).unwrap();
        store.install_dir(&d, &store.roots[0]).unwrap()
    }

    fn versions(cores: &[InstalledCore]) -> Vec<String> {
        let mut v: Vec<_> = cores.iter().map(|c| InstalledCore::dir_name(&c.info)).collect();
        v.sort();
        v
    }

    #[test]
    fn records_usage_per_particle() {
        let tmp = tempdir();
        let data = tmp.path();
        record_use(data, "com.example.a", &info("chromium", "156.0.1.1"), NOW - 20 * DAY).unwrap();
        record_use(data, "com.example.a", &info("chromium", "156.0.2.1"), NOW - DAY).unwrap();
        record_use(data, "com.example.b", &info("chromium", "156.0.2.1"), NOW - 3 * DAY).unwrap();
        let usage = read_usage(data).unwrap();
        assert_eq!(usage.get("chromium-156.0.2.1"), Some(&(NOW - DAY)));
        // The 20-day-old entry was pruned when the newer use was recorded.
        assert_eq!(usage.get("chromium-156.0.1.1"), None);
        let file: serde_json::Value = serde_json::from_slice(&fs::read(usage_file(data, "com.example.a").unwrap()).unwrap()).unwrap();
        assert_eq!(file["last"]["version"], "156.0.2.1");
        for bad in ["../x", "a/b.c", "nodots", "", "a..b"] {
            assert!(matches!(record_use(data, bad, &info("chromium", "1"), NOW), Err(Error::InvalidParticleId(_))), "{bad}");
        }
    }

    #[test]
    fn gc_keeps_in_use_newest_and_rollback_cores() {
        let tmp = tempdir();
        let store = Store::new(vec![tmp.join("cores")]);
        for v in ["155.0.1.1", "155.0.2.1", "156.0.1.1", "156.0.2.1", "156.0.3.1", "156.0.4.1"] {
            install(&tmp, &store, "chromium", v);
        }
        install(&tmp, &store, "system", "2.40.1");
        let data = tmp.join("data");
        record_use(&data, "com.example.old", &info("chromium", "156.0.1.1"), NOW - 2 * DAY).unwrap();
        record_use(&data, "com.example.stale", &info("chromium", "156.0.2.1"), NOW - 15 * DAY).unwrap();

        let usage = read_usage(&data).unwrap();
        let candidates = gc_candidates(&store.list(), &usage, NOW, GC_AGE, None);
        // Kept: 155.0.2.1 (newest of 155), 155.0.1.1 (its rollback),
        // 156.0.4.1 (newest), 156.0.3.1 (rollback), 156.0.1.1 (in use),
        // system (newest of its major).
        assert_eq!(versions(&candidates), vec!["chromium-156.0.2.1"]);

        let key = crate::SecretKey::generate();
        let m = manifest_json("stable", 1, NOW + DAY, vec![]);
        let m = crate::verify_manifest(&m, &crate::sign_manifest(&m, &[&key]), &[key.public()], "stable", NOW, None).unwrap();
        let report = collect_garbage(&store, &data, NOW, &m).unwrap();
        assert_eq!(versions(&report.removed), vec!["chromium-156.0.2.1"]);
        assert!(report.failed.is_empty());
        assert_eq!(store.list().len(), 6);
        // Nothing more to collect on a second run.
        assert!(collect_garbage(&store, &data, NOW, &m).unwrap().removed.is_empty());

        // A use far in the future does not keep a core.
        install(&tmp, &store, "chromium", "156.0.0.1");
        let mut far = read_usage(&data).unwrap();
        far.insert("chromium-156.0.0.1".into(), u64::MAX);
        assert_eq!(versions(&gc_candidates(&store.list(), &far, NOW, GC_AGE, None)), vec!["chromium-156.0.0.1"]);

        // An unreadable usage file stops collection instead of counting as unused.
        fs::write(usage_file(&data, "com.example.old").unwrap(), "{ truncated").unwrap();
        assert!(collect_garbage(&store, &data, NOW, &m).is_err());
        assert_eq!(store.list().len(), 7);
    }

    #[test]
    fn gc_does_not_keep_a_core_revoked_by_another_channel() {
        let tmp = tempdir();
        let store = Store::new(vec![tmp.join("cores")]);
        for v in ["156.0.1.1", "156.0.2.1", "156.0.3.1"] {
            install(&tmp, &store, "chromium", v);
        }
        fs::write(tmp.join("cores").join(neutron_manager::REVOKED_FILE), r#"["chromium-156.0.2.1"]"#).unwrap();
        let candidates = gc_candidates(&store.list(), &HashMap::new(), NOW, GC_AGE, None);
        assert_eq!(versions(&candidates), vec!["chromium-156.0.2.1"]);
    }

    #[test]
    fn gc_does_not_keep_an_insecure_rollback() {
        let tmp = tempdir();
        let store = Store::new(vec![tmp.join("cores")]);
        for v in ["156.0.1.1", "156.0.2.1", "156.0.3.1"] {
            install(&tmp, &store, "chromium", v);
        }
        let key = crate::SecretKey::generate();
        let m = manifest_json("stable", 1, 86_400, vec![core_release("chromium", "156.0.2.1", 100, true)]);
        let m = crate::verify_manifest(&m, &crate::sign_manifest(&m, &[&key]), &[key.public()], "stable", 0, None).unwrap();
        let candidates = gc_candidates(&store.list(), &HashMap::new(), NOW, GC_AGE, Some(&m));
        // 156.0.1.1 becomes the rollback version; the insecure one goes.
        assert_eq!(versions(&candidates), vec!["chromium-156.0.2.1"]);
    }
}
