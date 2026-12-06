//! Which core release this machine should run: staged rollout, rollback of
//! halted or revoked releases, and reporting of insecure installed cores.

use crate::manifest::{CoreRelease, Manifest};
use crate::{install_core, write_atomic, Error, Result};
use neutron_manager::{EngineRequirement, EngineVersion, InstalledCore, Store};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::Path;

/// A random per-machine identifier used only to place the machine in
/// rollout buckets. 32 lowercase hex characters.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MachineId(String);

impl MachineId {
    /// Reads the ID from `path`, creating it with fresh random bytes if the
    /// file is missing or invalid. Store it next to the core store it
    /// governs (per machine for the per-machine store).
    pub fn load_or_create(path: &Path) -> io::Result<MachineId> {
        if let Ok(text) = fs::read_to_string(path) {
            if let Some(id) = MachineId::parse(&text) {
                return Ok(id);
            }
        }
        let mut bytes = [0u8; 16];
        getrandom::fill(&mut bytes).map_err(|e| io::Error::other(e.to_string()))?;
        let id = MachineId(hex::encode(bytes));
        write_atomic(path, format!("{}\n", id.0).as_bytes())?;
        Ok(id)
    }
    pub fn parse(s: &str) -> Option<MachineId> {
        let s = s.trim();
        (s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit())).then(|| MachineId(s.to_ascii_lowercase()))
    }
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// The machine's bucket for a release, 0 to 99. Stable for a given machine
/// and release, independent across releases, so the same machines are not
/// always first.
pub fn rollout_bucket(machine: &MachineId, engine: &str, version: &str) -> u8 {
    let digest = Sha256::new()
        .chain_update(b"neutron-rollout\0")
        .chain_update(machine.0.as_bytes())
        .chain_update(b"\0")
        .chain_update(engine.as_bytes())
        .chain_update(b"\0")
        .chain_update(version.as_bytes())
        .finalize();
    let n = u64::from_be_bytes(digest[..8].try_into().expect("8 bytes"));
    (n % 100) as u8
}

/// Whether this machine is offered the release: its bucket is below the
/// rollout percentage.
pub fn in_rollout(machine: &MachineId, release: &CoreRelease) -> bool {
    rollout_bucket(machine, &release.engine, &release.version) < release.rollout
}

/// The platform key used in manifests: `<os>-<arch>` with os `linux`,
/// `macos`, or `windows` and arch `x64` or `arm64`.
pub fn current_platform() -> &'static str {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("linux", "x86_64") => "linux-x64",
        ("linux", "aarch64") => "linux-arm64",
        ("macos", "x86_64") => "macos-x64",
        ("macos", "aarch64") => "macos-arm64",
        ("windows", "x86_64") => "windows-x64",
        ("windows", "aarch64") => "windows-arm64",
        _ => "unknown",
    }
}

/// The major (first) part of an engine version.
pub fn major(version: &str) -> Option<u64> {
    EngineVersion::parse(version).map(|v| v.0[0])
}

/// The newest release of `engine` with this major version that is not
/// insecure, has an archive for `platform`, and whose rollout includes this
/// machine.
pub fn select_core<'a>(manifest: &'a Manifest, engine: &str, major_version: u64, platform: &str, machine: &MachineId) -> Option<&'a CoreRelease> {
    select(manifest, engine, major_version, platform, Some(machine))
}

/// [`select_core`], ignoring the rollout percentage when `machine` is `None`.
fn select<'a>(manifest: &'a Manifest, engine: &str, major_version: u64, platform: &str, machine: Option<&MachineId>) -> Option<&'a CoreRelease> {
    manifest
        .cores
        .iter()
        .filter(|r| r.engine == engine && major(&r.version) == Some(major_version))
        .filter(|r| !r.insecure && r.archives.contains_key(platform) && machine.is_none_or(|m| in_rollout(m, r)))
        .max_by_key(|r| r.engine_version())
}

/// The release to install when no installed core satisfies `requirement`,
/// as when a particle first starts on a machine: the newest release in the
/// requirement's range that is not insecure, not listed in `revoked` (core
/// directory names, such as every store root's `revoked.json`), and has an
/// archive for `platform`. Releases whose rollout includes this machine come
/// first; when none does, the newest with a rollout above 0, so a machine
/// outside a partial rollout can still start the particle.
pub fn select_for_requirement<'a>(
    manifest: &'a Manifest,
    requirement: &EngineRequirement,
    revoked: &[String],
    platform: &str,
    machine: &MachineId,
) -> Option<&'a CoreRelease> {
    let candidates = || {
        manifest
            .cores
            .iter()
            .filter(|r| r.engine == requirement.engine && requirement.range.matches(&r.engine_version().semver()))
            .filter(|r| !r.insecure && r.rollout > 0 && r.archives.contains_key(platform) && !revoked.contains(&r.label()))
    };
    candidates()
        .filter(|r| in_rollout(machine, r))
        .max_by_key(|r| r.engine_version())
        .or_else(|| candidates().max_by_key(|r| r.engine_version()))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// Download and install this release. Older versions stay installed, so
    /// the previous one remains available for rollback.
    Install(CoreRelease),
    /// The installed core was halted (`rollout: 0`) or revoked
    /// (`insecure`); remove it once `to` (same engine) is installed, so
    /// particles fall back to `to`.
    RollBack { remove: InstalledCore, to: String },
}

/// What to do for every (engine, major version) that has an installed core.
/// Installs come before rollbacks, so [`apply_action`] in order never
/// removes a core before its replacement is present. Installing an engine
/// or major for the first time is left to the caller (see [`select_core`]).
///
/// Every installed insecure core is removed once a good core of its engine
/// and major is installed or planned, whichever version it is. A machine
/// that runs an insecure core gets the fix regardless of its rollout.
///
/// Only cores from `manifest`'s channel take part, plus cores with no
/// recorded channel (installed by hand). A core from another channel, such
/// as beta after switching to stable, neither blocks this channel's updates
/// nor is judged by a manifest that does not list it; plan and record
/// revocations for it with its own channel's manifest ([`channels_in_use`]).
pub fn plan_core_updates(manifest: &Manifest, installed: &[InstalledCore], platform: &str, machine: &MachineId) -> Vec<Action> {
    let mut groups: BTreeMap<(String, u64), Vec<&InstalledCore>> = BTreeMap::new();
    for core in installed {
        if let Some(m) = major(&core.info.version) {
            // Every installed engine and major gets a group, but only this
            // channel's cores (and unrecorded ones) are in it.
            let group = groups.entry((core.info.engine.clone(), m)).or_default();
            if core_channel(core).is_none_or(|ch| ch == manifest.channel) {
                group.push(core);
            }
        }
    }
    let version_of = |c: &InstalledCore| EngineVersion::parse(&c.info.version).expect("read_core validated it");
    let release_of = |c: &InstalledCore| manifest.cores.iter().find(|r| r.engine == c.info.engine && r.engine_version() == version_of(c));
    let insecure = |c: &InstalledCore| release_of(c).is_some_and(|r| r.insecure);
    let pulled = |c: &InstalledCore| release_of(c).is_some_and(|r| r.insecure || r.rollout == 0);
    let mut installs = Vec::new();
    let mut rollbacks = Vec::new();
    for ((engine, m), cores) in groups {
        if cores.is_empty() {
            // Only other channels' cores: this channel's release goes in
            // beside them.
            if let Some(target) = select_core(manifest, &engine, m, platform, machine) {
                installs.push(Action::Install(target.clone()));
            }
            continue;
        }
        let has_insecure = cores.iter().any(|c| insecure(c));
        let target = select(manifest, &engine, m, platform, (!has_insecure).then_some(machine));
        let newest = cores.iter().map(|c| version_of(c)).max().expect("group is not empty");
        let mut removed: Vec<&InstalledCore> = Vec::new();
        // The good version that pulled cores fall back to, if any.
        let mut good: Option<String> = None;
        if let Some(target) = target {
            let target_v = target.engine_version();
            let target_installed = cores.iter().any(|c| version_of(c) == target_v);
            if target_v > newest {
                installs.push(Action::Install(target.clone()));
                good = Some(target.version.clone());
            } else if target_v < newest && cores.iter().any(|c| version_of(c) == newest && pulled(c)) {
                // Roll back only when the newest installed version is halted
                // or revoked; a newer core installed some other way is left
                // alone.
                if !target_installed {
                    installs.push(Action::Install(target.clone()));
                }
                for c in cores.iter().filter(|c| version_of(c) > target_v && pulled(c)) {
                    rollbacks.push(Action::RollBack { remove: (*c).clone(), to: target.version.clone() });
                    removed.push(c);
                }
                good = Some(target.version.clone());
            } else if target_installed {
                good = Some(target.version.clone());
            }
        }
        // No downloadable target: fall back to the newest installed core
        // that is not pulled.
        let good = good.or_else(|| cores.iter().filter(|c| !pulled(c)).max_by_key(|c| version_of(c)).map(|c| c.info.version.clone()));
        let Some(good) = good else { continue };
        for c in cores.iter().filter(|c| insecure(c) && !removed.contains(c)) {
            rollbacks.push(Action::RollBack { remove: (*c).clone(), to: good.clone() });
        }
    }
    installs.extend(rollbacks);
    installs
}

/// `<root>/channels.json`: core directory name to the channel it was
/// installed from.
pub const CHANNELS_FILE: &str = "channels.json";

fn read_channels(root: &Path) -> BTreeMap<String, String> {
    fs::read(root.join(CHANNELS_FILE)).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

pub(crate) fn record_channel(root: &Path, dir_name: &str, channel: &str) -> io::Result<()> {
    let mut channels = read_channels(root);
    if channels.get(dir_name).map(String::as_str) == Some(channel) {
        return Ok(());
    }
    channels.insert(dir_name.to_owned(), channel.to_owned());
    write_atomic(&root.join(CHANNELS_FILE), &serde_json::to_vec_pretty(&channels).expect("map serializes"))
}

/// The channel an installed core came from, or `None` if it was installed
/// by hand.
pub fn core_channel(core: &InstalledCore) -> Option<String> {
    let root = core.dir.parent()?;
    read_channels(root).remove(&InstalledCore::dir_name(&core.info))
}

/// The channels the installed cores came from, sorted and without
/// duplicates. The updater fetches each one's manifest, so a core from a
/// channel the user left is still updated and revoked by that channel.
pub fn channels_in_use(installed: &[InstalledCore]) -> Vec<String> {
    let mut out: Vec<String> = installed.iter().filter_map(core_channel).collect();
    out.sort();
    out.dedup();
    out
}

/// Adds the manifest's insecure releases to `root`'s revocation list
/// ([`neutron_manager::REVOKED_FILE`]), which the launcher reads so it never
/// starts a particle on a revoked core, even offline. Call it with every
/// accepted manifest, for each store root the updater manages. Entries are
/// never dropped: a release once revoked stays revoked.
pub fn record_revocations(root: &Path, manifest: &Manifest) -> io::Result<()> {
    add_revocations(root, manifest, |_| true)
}

/// [`record_revocations`] for a package channel ([`crate::PackageSource`]),
/// which may revoke only the cores it installed: `cores`.
pub fn record_revocations_for(root: &Path, manifest: &Manifest, cores: &[InstalledCore]) -> io::Result<()> {
    let names: Vec<String> = cores.iter().map(|c| InstalledCore::dir_name(&c.info)).collect();
    if !manifest.cores.iter().any(|r| r.insecure && names.contains(&r.label())) {
        return Ok(());
    }
    add_revocations(root, manifest, |label| names.iter().any(|n| n == label))
}

fn add_revocations(root: &Path, manifest: &Manifest, allowed: impl Fn(&str) -> bool) -> io::Result<()> {
    let mut list = neutron_manager::revoked(root);
    let before = list.len();
    for r in manifest.cores.iter().filter(|r| r.insecure && allowed(&r.label())) {
        let name = r.label();
        if !list.contains(&name) {
            list.push(name);
        }
    }
    if list.len() == before && root.join(neutron_manager::REVOKED_FILE).exists() {
        return Ok(());
    }
    list.sort();
    write_atomic(&root.join(neutron_manager::REVOKED_FILE), &serde_json::to_vec_pretty(&list).expect("list serializes"))
}

/// Carries out one [`Action`] planned from `channel`'s manifest: installs
/// into `root`, or removes the rolled back core after checking that the
/// core `<engine>-<to>` is installed. Removal fails while a running particle
/// holds the core (see [`neutron_manager::InstalledCore::lease`]); run the
/// plan again later.
pub fn apply_action(store: &Store, root: &Path, action: &Action, channel: &str, platform: &str, work_dir: &Path) -> Result<()> {
    match action {
        Action::Install(release) => install_core(store, root, release, Some(channel), platform, work_dir).map(|_| ()),
        Action::RollBack { remove, to } => {
            // The exact directory name, so a leftover staging directory such
            // as `.chromium-156.0.1.1.installing` never counts.
            let name = format!("{}-{to}", remove.info.engine);
            let present = store.list().iter().any(|c| InstalledCore::dir_name(&c.info) == name);
            if !present {
                return Err(Error::Io(io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("not rolling back {}: {}-{to} is not installed", remove.dir.display(), remove.info.engine),
                )));
            }
            Ok(store.remove(remove)?)
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InsecureCore {
    pub core: InstalledCore,
    pub advisory: Option<String>,
}

/// Installed cores the manifest marks insecure, so the CLI can warn and the
/// launcher can refuse them.
pub fn insecure_installed(manifest: &Manifest, installed: &[InstalledCore]) -> Vec<InsecureCore> {
    installed
        .iter()
        .filter_map(|core| {
            let v = EngineVersion::parse(&core.info.version)?;
            let release = manifest.cores.iter().find(|r| r.insecure && r.engine == core.info.engine && r.engine_version() == v)?;
            Some(InsecureCore { core: core.clone(), advisory: release.advisory.clone() })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::*;
    use crate::{sign_manifest, verify_manifest, SecretKey};
    use neutron_manager::CoreInfo;
    use serde_json::Value;

    fn manifest(cores: Vec<Value>) -> Manifest {
        let key = SecretKey::generate();
        let m = manifest_json("stable", 1, 86_400, cores);
        verify_manifest(&m, &sign_manifest(&m, &[&key]), &[key.public()], "stable", 0, None).unwrap()
    }

    fn installed(engine: &str, version: &str) -> InstalledCore {
        InstalledCore {
            dir: format!("/cores/{engine}-{version}").into(),
            info: CoreInfo { engine: engine.into(), version: version.into(), host: "host".into(), ..Default::default() },
        }
    }

    fn machine(n: u32) -> MachineId {
        MachineId::parse(&format!("{n:032x}")).unwrap()
    }

    #[test]
    fn machine_id_is_persisted() {
        let tmp = tempdir();
        let path = tmp.join("state/machine-id");
        let a = MachineId::load_or_create(&path).unwrap();
        let b = MachineId::load_or_create(&path).unwrap();
        assert_eq!(a, b);
        assert_eq!(a.as_str().len(), 32);
        fs::write(&path, "garbage").unwrap();
        assert_ne!(MachineId::load_or_create(&path).unwrap(), a);
    }

    #[test]
    fn rollout_buckets_are_stable_and_proportional() {
        let m = machine(42);
        let b = rollout_bucket(&m, "chromium", "156.0.1.1");
        for _ in 0..10 {
            assert_eq!(rollout_bucket(&m, "chromium", "156.0.1.1"), b);
        }
        assert_eq!(rollout_bucket(&MachineId::parse(&"AB".repeat(16)).unwrap(), "c", "1"), rollout_bucket(&MachineId::parse(&"ab".repeat(16)).unwrap(), "c", "1"));
        let n = 10_000;
        for pct in [0u8, 1, 10, 50, 90, 100] {
            let mut release: CoreRelease = serde_json::from_value(core_release("chromium", "156.0.1.1", pct, false)).unwrap();
            release.rollout = pct;
            let count = (0..n).filter(|i| in_rollout(&machine(*i), &release)).count();
            let expected = n as usize * pct as usize / 100;
            assert!(count.abs_diff(expected) <= 250, "{pct}%: {count} of {n}");
            if pct == 0 {
                assert_eq!(count, 0);
            }
            if pct == 100 {
                assert_eq!(count, n as usize);
            }
        }
        // Raising the percentage only adds machines.
        let r = |pct| {
            let mut r: CoreRelease = serde_json::from_value(core_release("chromium", "156.0.1.1", pct, false)).unwrap();
            r.rollout = pct;
            r
        };
        let (r10, r20) = (r(10), r(20));
        assert!((0..n).all(|i| !in_rollout(&machine(i), &r10) || in_rollout(&machine(i), &r20)));
        // Different releases bucket independently.
        let same = (0..1000).filter(|i| rollout_bucket(&machine(*i), "chromium", "156.0.1.1") == rollout_bucket(&machine(*i), "chromium", "156.0.1.2")).count();
        assert!(same < 50, "{same}");
    }

    #[test]
    fn never_selects_insecure_releases() {
        let m = manifest(vec![
            core_release("chromium", "156.0.1.1", 100, false),
            core_release("chromium", "156.0.2.1", 100, true),
            core_release("chromium", "157.0.1.1", 100, true),
        ]);
        let p = current_platform();
        for i in 0..200 {
            assert_eq!(select_core(&m, "chromium", 156, p, &machine(i)).unwrap().version, "156.0.1.1");
            assert!(select_core(&m, "chromium", 157, p, &machine(i)).is_none());
        }
        let plan = plan_core_updates(&m, &[installed("chromium", "156.0.0.1"), installed("chromium", "157.0.0.1")], p, &machine(1));
        assert_eq!(plan.len(), 1);
        assert!(matches!(&plan[0], Action::Install(r) if r.version == "156.0.1.1"));
    }

    #[test]
    fn selects_newest_in_rollout_within_major() {
        let m = manifest(vec![
            core_release("chromium", "156.0.1.1", 100, false),
            core_release("chromium", "156.0.3.1", 50, false),
            core_release("chromium", "157.0.0.1", 100, false),
            core_release("system", "156.0", 100, false),
        ]);
        let p = current_platform();
        let mut saw = [0, 0];
        for i in 0..400 {
            let id = machine(i);
            let r = select_core(&m, "chromium", 156, p, &id).unwrap();
            let in_canary = rollout_bucket(&id, "chromium", "156.0.3.1") < 50;
            assert_eq!(r.version, if in_canary { "156.0.3.1" } else { "156.0.1.1" });
            saw[in_canary as usize] += 1;
        }
        assert!(saw[0] > 100 && saw[1] > 100, "{saw:?}");
        assert!(select_core(&m, "chromium", 156, "plan9-mips", &machine(1)).is_none());
        // Never crosses a major.
        let plan = plan_core_updates(&m, &[installed("chromium", "156.0.1.1")], p, &machine(1));
        assert!(plan.iter().all(|a| matches!(a, Action::Install(r) if r.version.starts_with("156."))));
    }

    #[test]
    fn rolls_back_halted_and_revoked_releases() {
        let p = current_platform();
        let have = [installed("chromium", "156.0.1.1"), installed("chromium", "156.0.2.1")];
        // 156.0.2.1 halted: roll back to the installed 156.0.1.1.
        let halted = manifest(vec![core_release("chromium", "156.0.1.1", 100, false), core_release("chromium", "156.0.2.1", 0, false)]);
        assert_eq!(plan_core_updates(&halted, &have, p, &machine(1)), vec![Action::RollBack { remove: have[1].clone(), to: "156.0.1.1".into() }]);
        // Revoked with no newer fix, and the previous one not installed: install it first.
        let revoked = manifest(vec![core_release("chromium", "156.0.0.9", 100, false), core_release("chromium", "156.0.2.1", 100, true)]);
        assert_eq!(
            plan_core_updates(&revoked, &have, p, &machine(1)),
            vec![
                Action::Install(revoked.cores[0].clone()),
                Action::RollBack { remove: have[1].clone(), to: "156.0.0.9".into() }
            ]
        );
        // A newer core the channel does not know about is left alone.
        let unknown = manifest(vec![core_release("chromium", "156.0.1.1", 100, false)]);
        assert!(plan_core_updates(&unknown, &have, p, &machine(1)).is_empty());
        // A lowered but nonzero rollout does not flap machines back.
        let narrowed = manifest(vec![core_release("chromium", "156.0.1.1", 100, false), core_release("chromium", "156.0.2.1", 1, false)]);
        let out = (0..100).map(machine).find(|id| rollout_bucket(id, "chromium", "156.0.2.1") >= 1).unwrap();
        assert!(plan_core_updates(&narrowed, &have, p, &out).is_empty());
    }

    #[test]
    fn removes_every_insecure_core() {
        let p = current_platform();
        // The fix is in a 10% rollout; a machine outside it that runs the
        // insecure version still gets it.
        let m = manifest(vec![core_release("chromium", "156.0.1.1", 100, true), core_release("chromium", "156.0.2.1", 10, false)]);
        let out = (0..100).map(machine).find(|id| rollout_bucket(id, "chromium", "156.0.2.1") >= 10).unwrap();
        let have = [installed("chromium", "156.0.1.1")];
        assert_eq!(
            plan_core_updates(&m, &have, p, &out),
            vec![Action::Install(m.cores[1].clone()), Action::RollBack { remove: have[0].clone(), to: "156.0.2.1".into() }]
        );
        // An insecure core that is not the newest installed one.
        let m = manifest(vec![core_release("chromium", "156.0.1.1", 100, true), core_release("chromium", "156.0.2.1", 100, false)]);
        let have = [installed("chromium", "156.0.1.1"), installed("chromium", "156.0.2.1")];
        assert_eq!(plan_core_updates(&m, &have, p, &machine(1)), vec![Action::RollBack { remove: have[0].clone(), to: "156.0.2.1".into() }]);
        // Nothing downloadable, but a good older copy is installed.
        let m = manifest(vec![core_release("chromium", "156.0.2.1", 100, true)]);
        assert_eq!(plan_core_updates(&m, &have, p, &machine(1)), vec![Action::RollBack { remove: have[1].clone(), to: "156.0.1.1".into() }]);
        // No good core at all: nothing to fall back to (the launcher refuses
        // the revoked one through the revocation list).
        assert!(plan_core_updates(&m, &have[1..], p, &machine(1)).is_empty());
    }

    #[test]
    fn cores_from_another_channel_do_not_block_updates() {
        let tmp = tempdir();
        let root = tmp.join("cores");
        let beta = InstalledCore { dir: root.join("chromium-156.0.9.1"), ..installed("chromium", "156.0.9.1") };
        record_channel(&root, "chromium-156.0.9.1", "beta").unwrap();
        let stable = manifest(vec![core_release("chromium", "156.0.5.1", 100, false)]);
        // Stable's release is installed although a newer beta core is present.
        assert_eq!(plan_core_updates(&stable, std::slice::from_ref(&beta), current_platform(), &machine(1)), vec![Action::Install(stable.cores[0].clone())]);
        assert_eq!(core_channel(&beta).as_deref(), Some("beta"));
        assert_eq!(channels_in_use(&[beta.clone(), installed("chromium", "156.0.1.1")]), vec!["beta".to_string()]);
        // Without a record the core counts as this channel's, as before.
        let unrecorded = installed("chromium", "156.0.9.1");
        assert!(plan_core_updates(&stable, &[unrecorded], current_platform(), &machine(1)).is_empty());
    }

    #[test]
    fn revocations_are_recorded_for_the_launcher() {
        let tmp = tempdir();
        let root = tmp.join("cores");
        let store = Store::new(vec![root.clone()]);
        for v in ["156.0.1.1", "156.0.2.1"] {
            let d = tmp.join(format!("src-{v}"));
            fs::create_dir_all(&d).unwrap();
            fs::write(d.join("host"), "x").unwrap();
            fs::write(d.join("core.json"), format!(r#"{{"engine":"chromium","version":"{v}","host":"host"}}"#)).unwrap();
            store.install_dir(&d, &root).unwrap();
        }
        let reqs = neutron_manager::parse_requirements(serde_json::json!({ "chromium": "^156" }).as_object().unwrap()).unwrap();
        assert_eq!(store.resolve(&reqs).unwrap().info.version, "156.0.2.1");
        record_revocations(&root, &manifest(vec![core_release("chromium", "156.0.2.1", 100, true)])).unwrap();
        assert_eq!(store.resolve(&reqs).unwrap().info.version, "156.0.1.1");
        // A later manifest that no longer lists it does not un-revoke it.
        record_revocations(&root, &manifest(vec![])).unwrap();
        assert_eq!(store.resolve(&reqs).unwrap().info.version, "156.0.1.1");
    }

    #[test]
    fn apply_rollback_requires_the_target() {
        let tmp = tempdir();
        let root = tmp.join("cores");
        let store = Store::new(vec![root.clone()]);
        let src = |v: &str| {
            let d = tmp.join(format!("src-{v}"));
            fs::create_dir_all(&d).unwrap();
            fs::write(d.join("host"), "x").unwrap();
            fs::write(d.join("core.json"), format!(r#"{{"engine":"chromium","version":"{v}","host":"host"}}"#)).unwrap();
            d
        };
        let new = store.install_dir(&src("156.0.2.1"), &root).unwrap();
        let action = Action::RollBack { remove: new.clone(), to: "156.0.1.1".into() };
        assert!(apply_action(&store, &root, &action, "stable", current_platform(), &tmp.join("w")).is_err());
        assert_eq!(store.list().len(), 1);
        store.install_dir(&src("156.0.1.1"), &root).unwrap();
        apply_action(&store, &root, &action, "stable", current_platform(), &tmp.join("w")).unwrap();
        let left: Vec<_> = store.list().into_iter().map(|c| c.info.version).collect();
        assert_eq!(left, vec!["156.0.1.1".to_string()]);
    }

    #[test]
    fn reports_insecure_installed_cores() {
        let m = manifest(vec![core_release("chromium", "156.0.1.1", 100, true), core_release("chromium", "156.0.2.1", 100, false)]);
        let have = [installed("chromium", "156.0.1.1"), installed("chromium", "156.0.2.1"), installed("system", "156.0.1.1")];
        let bad = insecure_installed(&m, &have);
        assert_eq!(bad.len(), 1);
        assert_eq!(bad[0].core, have[0]);
        assert_eq!(bad[0].advisory.as_deref(), Some("CVE-2026-0001"));
    }
}
