//! The core store: where cores are installed, which ones are installed, and
//! which core a particle's engine requirement resolves to.
//!
//! A core is a read-only directory holding a `core.json`:
//!
//! ```json
//! { "engine": "chromium", "version": "156.0.8078.129", "host": "neutron-core-host" }
//! ```
//!
//! `host` is the core host executable, relative to the core directory.
//! `"bundleHost": true` says the host is one self-contained file that may be
//! copied out of the core, as the macOS launcher does to give each particle
//! its own app bundle.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::cmp::Ordering;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CoreInfo {
    pub engine: String,
    pub version: String,
    pub host: String,
    /// Protocol capabilities the core reports, recorded at install time.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub capabilities: Vec<String>,
    /// The host may be copied out of the core into a particle's app bundle.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub bundle_host: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstalledCore {
    pub dir: PathBuf,
    pub info: CoreInfo,
}

impl InstalledCore {
    pub fn host_path(&self) -> PathBuf {
        self.dir.join(&self.info.host)
    }
    /// Directory name used for a core: `<engine>-<version>`.
    pub fn dir_name(info: &CoreInfo) -> String {
        format!("{}-{}", info.engine, info.version)
    }

    /// Marks the core as in use until the returned lease is dropped. The
    /// launcher holds one for every core a particle runs on, for the whole
    /// run; [`Store::remove`] refuses a core with any lease, whichever user
    /// holds it and however long the particle has been running.
    ///
    /// The lease is a shared lock on `core.json`, which works in a read-only
    /// core and in the per-machine store without write access. Fails with
    /// [`io::ErrorKind::NotFound`] if the core was removed meanwhile.
    pub fn lease(&self) -> io::Result<CoreLease> {
        let file = fs::File::open(self.dir.join("core.json"))?;
        file.lock_shared()?;
        // Removal renames the core away while holding the exclusive lock, so
        // if the path still holds a core now, it stays until we let go.
        if !self.dir.join("core.json").is_file() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("{} was removed", self.dir.display()),
            ));
        }
        Ok(CoreLease(file))
    }
}

/// A core in use; see [`InstalledCore::lease`]. Dropping it releases the lock.
#[derive(Debug)]
pub struct CoreLease(#[allow(dead_code)] fs::File);

/// An engine version as numeric parts, compared part by part. Chromium uses
/// four parts (`156.0.8078.129`), WebKit and WebView2 vary.
#[derive(Debug, Clone)]
pub struct EngineVersion(pub Vec<u64>);

impl EngineVersion {
    pub fn parse(s: &str) -> Option<EngineVersion> {
        let parts: Option<Vec<u64>> = s.split('.').map(|p| p.parse().ok()).collect();
        parts.filter(|p| !p.is_empty()).map(EngineVersion)
    }
    /// The first three parts as semver, for matching ranges such as `^156`.
    pub fn semver(&self) -> semver::Version {
        let p = |i: usize| self.0.get(i).copied().unwrap_or(0);
        semver::Version::new(p(0), p(1), p(2))
    }
}

// Equality follows ordering, so 1.0 equals 1.0.0.
impl PartialEq for EngineVersion {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other).is_eq()
    }
}
impl Eq for EngineVersion {}

impl PartialOrd for EngineVersion {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for EngineVersion {
    fn cmp(&self, other: &Self) -> Ordering {
        let n = self.0.len().max(other.0.len());
        (0..n)
            .map(|i| self.0.get(i).unwrap_or(&0).cmp(other.0.get(i).unwrap_or(&0)))
            .find(|o| o.is_ne())
            .unwrap_or(Ordering::Equal)
    }
}

/// One acceptable engine from a particle's `engine` object, such as
/// `"chromium": "^156"`. A range of `"*"` accepts any version.
#[derive(Debug, Clone, PartialEq)]
pub struct EngineRequirement {
    pub engine: String,
    pub range: semver::VersionReq,
}

impl EngineRequirement {
    pub fn matches(&self, info: &CoreInfo) -> bool {
        info.engine == self.engine
            && EngineVersion::parse(&info.version).is_some_and(|v| self.range.matches(&v.semver()))
    }
}

/// Parses a particle's `engine` object. Its entries are alternatives in order
/// of preference.
pub fn parse_requirements(engine: &Map<String, Value>) -> Result<Vec<EngineRequirement>, String> {
    if engine.is_empty() {
        return Err("engine must name at least one engine".into());
    }
    engine
        .iter()
        .map(|(name, range)| {
            let range = range.as_str().ok_or_else(|| format!("engine.{name} must be a version range string"))?;
            let range = semver::VersionReq::parse(range).map_err(|e| format!("engine.{name}: {e}"))?;
            Ok(EngineRequirement { engine: name.clone(), range })
        })
        .collect()
}

/// The directories cores live in, searched in order. `NEUTRON_CORES`
/// (a path list) replaces the defaults. Per-machine stores come first: only
/// administrators can write to them, so they cannot be tampered with by the
/// user's own processes.
pub fn default_roots() -> Vec<PathBuf> {
    if let Some(list) = std::env::var_os("NEUTRON_CORES") {
        return std::env::split_paths(&list).collect();
    }
    let mut roots = Vec::new();
    if cfg!(target_os = "macos") {
        roots.push(PathBuf::from("/Library/Application Support/Neutron/cores"));
    } else if cfg!(windows) {
        roots.extend(std::env::var_os("ProgramFiles").map(|p| PathBuf::from(p).join("Neutron").join("cores")));
    } else {
        roots.push(PathBuf::from("/opt/neutron/cores"));
    }
    roots.extend(user_root());
    roots
}

/// The per-user store root, which needs no administrator rights: the last
/// entry of `NEUTRON_CORES` when it is set, otherwise the default per-user
/// directory. None when the environment names no home directory.
pub fn user_root() -> Option<PathBuf> {
    if let Some(list) = std::env::var_os("NEUTRON_CORES") {
        return std::env::split_paths(&list).last();
    }
    let home = |rest: &str| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(rest));
    if cfg!(target_os = "macos") {
        home("Library/Application Support/Neutron/cores")
    } else if cfg!(windows) {
        std::env::var_os("LOCALAPPDATA").map(|p| PathBuf::from(p).join("Neutron").join("cores"))
    } else {
        let data = std::env::var_os("XDG_DATA_HOME").map(PathBuf::from).or_else(|| home(".local/share"));
        data.map(|d| d.join("neutron").join("cores"))
    }
}

pub struct Store {
    pub roots: Vec<PathBuf>,
}

/// A JSON array of core directory names (`<engine>-<version>`) in a store
/// root whose releases were revoked as insecure. neutron-update writes it
/// from the last verified manifest; [`Store::resolve`] never returns a core
/// it lists, so particles stop running on a revoked core even offline.
pub const REVOKED_FILE: &str = "revoked.json";

/// The core directory names listed in `root`'s [`REVOKED_FILE`]. A missing
/// or unreadable file lists nothing.
pub fn revoked(root: &Path) -> Vec<String> {
    fs::read(root.join(REVOKED_FILE)).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

impl Store {
    pub fn new(roots: Vec<PathBuf>) -> Store {
        Store { roots }
    }
    pub fn open_default() -> Store {
        Store::new(default_roots())
    }

    /// Every valid installed core. Directories without a readable
    /// `core.json`, or whose host is missing, are skipped.
    pub fn list(&self) -> Vec<InstalledCore> {
        let mut cores = Vec::new();
        for root in &self.roots {
            let Ok(entries) = fs::read_dir(root) else { continue };
            for entry in entries.flatten() {
                let dir = entry.path();
                // Staging (.x.installing), leftover (.x.old), and renamed
                // directories are never cores.
                if let Some(core) = read_core(&dir) {
                    if entry.file_name().to_str() == Some(InstalledCore::dir_name(&core.info).as_str()) {
                        cores.push(core);
                    }
                }
            }
        }
        cores
    }

    /// Whether the core's root lists it in [`REVOKED_FILE`].
    pub fn is_revoked(core: &InstalledCore) -> bool {
        core.dir.parent().is_some_and(|root| revoked(root).contains(&InstalledCore::dir_name(&core.info)))
    }

    /// The core for the first requirement that any installed core satisfies,
    /// choosing the newest matching version. A core any root revokes is
    /// skipped in every root, so a revocation the user's update recorded in
    /// the per-user store also stops a copy in the per-machine store that
    /// the user cannot remove.
    ///
    /// Roots are searched in order and the first root with a match wins, so
    /// a core the user can write never overrides one in an admin-only root.
    pub fn resolve(&self, requirements: &[EngineRequirement]) -> Option<InstalledCore> {
        let revoked: Vec<String> = self.roots.iter().flat_map(|r| revoked(r)).collect();
        requirements.iter().find_map(|req| {
            self.roots.iter().find_map(|root| {
                Store::new(vec![root.clone()])
                    .list()
                    .into_iter()
                    .filter(|c| req.matches(&c.info) && !revoked.contains(&InstalledCore::dir_name(&c.info)))
                    .max_by_key(|c| EngineVersion::parse(&c.info.version))
            })
        })
    }

    /// Installs a prepared core directory into `root` (one of `roots`) by
    /// copying it to a temporary name and renaming it into place, so a
    /// half-copied core is never visible. Replaces an existing core with the
    /// same engine and version.
    pub fn install_dir(&self, source: &Path, root: &Path) -> io::Result<InstalledCore> {
        let core = read_core(source)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, format!("{} is not a core: no valid core.json", source.display())))?;
        fs::create_dir_all(root)?;
        // One install per root at a time: installers share the staging names.
        let lock = fs::File::create(root.join(".install.lock"))?;
        lock.lock()?;
        let name = InstalledCore::dir_name(&core.info);
        let staging = root.join(format!(".{name}.installing"));
        if staging.exists() {
            make_writable(&staging)?;
            fs::remove_dir_all(&staging)?;
        }
        copy_tree(source, &staging)?;
        let target = root.join(&name);
        if target.exists() {
            let old = root.join(format!(".{name}.old"));
            if old.exists() {
                make_writable(&old)?;
                fs::remove_dir_all(&old)?;
            }
            rename_dir(&target, &old)?;
            fs::rename(&staging, &target)?;
            make_writable(&old)?;
            fs::remove_dir_all(&old)?;
        } else {
            fs::rename(&staging, &target)?;
        }
        set_read_only(&target)?;
        read_core(&target).ok_or_else(|| io::Error::other("installed core is unreadable"))
    }

    /// Removes an installed core. Fails with [`io::ErrorKind::ResourceBusy`]
    /// while a particle holds a [`CoreLease`] on it.
    pub fn remove(&self, core: &InstalledCore) -> io::Result<()> {
        let file = fs::File::open(core.dir.join("core.json"))?;
        match file.try_lock() {
            Ok(()) => {}
            Err(fs::TryLockError::WouldBlock) => {
                return Err(io::Error::new(
                    io::ErrorKind::ResourceBusy,
                    format!("{} is in use by a running particle", core.dir.display()),
                ))
            }
            Err(fs::TryLockError::Error(e)) => return Err(e),
        }
        // Rename it out of the store under the lock, so no launcher can lease
        // it between the check and the removal; list() ignores dot names.
        let name = core
            .dir
            .file_name()
            .ok_or_else(|| io::Error::other("core directory has no name"))?
            .to_string_lossy()
            .into_owned();
        let trash = core.dir.with_file_name(format!(".{name}.removing"));
        if trash.exists() {
            make_writable(&trash)?;
            fs::remove_dir_all(&trash)?;
        }
        // Windows refuses to rename a directory with an open file in it, so
        // let go first there; a lease taken in between keeps core.json open
        // and makes the rename fail instead.
        #[cfg(windows)]
        drop(file);
        rename_dir(&core.dir, &trash)?;
        #[cfg(not(windows))]
        drop(file);
        make_writable(&trash)?;
        fs::remove_dir_all(&trash)
    }
}

pub fn read_core(dir: &Path) -> Option<InstalledCore> {
    let text = fs::read_to_string(dir.join("core.json")).ok()?;
    let info: CoreInfo = serde_json::from_str(&text).ok()?;
    EngineVersion::parse(&info.version)?;
    // engine and version become a directory name.
    if !valid_engine(&info.engine) {
        return None;
    }
    // The host must be a regular file inside the core after following
    // symlinks, so nothing outside the core decides what particles run.
    let host = Path::new(&info.host);
    if info.host.is_empty() || host.is_absolute() || host.components().any(|c| !matches!(c, std::path::Component::Normal(_))) {
        return None;
    }
    let root = fs::canonicalize(dir).ok()?;
    let resolved = fs::canonicalize(dir.join(host)).ok()?;
    if !resolved.starts_with(&root) || !resolved.is_file() {
        return None;
    }
    Some(InstalledCore { dir: dir.to_path_buf(), info })
}

/// Engine names: lowercase letters, digits, `_` and `-`, starting with a
/// letter or digit.
/// Creates `dir` and its missing parents, each only this user can open
/// (0700 on Unix, whatever the umask). For per-user state that update
/// checks require to be private, such as the particle data directory.
pub fn create_private_dir(dir: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(dir)
}

pub fn valid_engine(engine: &str) -> bool {
    engine.len() <= 64
        && engine.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
        && engine.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
}

fn copy_tree(from: &Path, to: &Path) -> io::Result<()> {
    copy_tree_in(from, to, from)
}

fn copy_tree_in(from: &Path, to: &Path, top: &Path) -> io::Result<()> {
    fs::create_dir_all(to)?;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        let dest = to.join(entry.file_name());
        if kind.is_dir() {
            copy_tree_in(&entry.path(), &dest, top)?;
        } else if kind.is_symlink() {
            // Relative links that stay inside the core (macOS frameworks
            // use them) are kept; anything else is refused.
            let target = fs::read_link(entry.path())?;
            let inside = !target.is_absolute()
                && entry.path().parent().map(|p| p.join(&target)).is_some_and(|t| {
                    let depth = t.strip_prefix(top).map(|r| {
                        r.components().try_fold(0i32, |d, c| match c {
                            std::path::Component::ParentDir if d == 0 => None,
                            std::path::Component::ParentDir => Some(d - 1),
                            std::path::Component::CurDir => Some(d),
                            _ => Some(d + 1),
                        })
                    });
                    matches!(depth, Ok(Some(_)))
                });
            if !inside {
                return Err(io::Error::new(io::ErrorKind::InvalidData, format!("{} links outside the core", entry.path().display())));
            }
            copy_symlink(&entry.path(), &dest)?;
        } else {
            fs::copy(entry.path(), &dest)?;
        }
    }
    Ok(())
}

#[cfg(unix)]
fn copy_symlink(from: &Path, to: &Path) -> io::Result<()> {
    // macOS frameworks rely on relative symlinks (Versions/Current).
    std::os::unix::fs::symlink(fs::read_link(from)?, to)
}
#[cfg(not(unix))]
fn copy_symlink(from: &Path, to: &Path) -> io::Result<()> {
    fs::copy(from, to).map(|_| ())
}

fn walk(dir: &Path, f: &mut dyn FnMut(&Path, bool) -> io::Result<()>) -> io::Result<()> {
    f(dir, true)?;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        if kind.is_symlink() {
            continue;
        }
        if kind.is_dir() {
            walk(&entry.path(), f)?;
        } else {
            f(&entry.path(), false)?;
        }
    }
    Ok(())
}

fn set_mode(path: &Path, writable: bool) -> io::Result<()> {
    let mut perms = fs::metadata(path)?.permissions();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = perms.mode();
        perms.set_mode(if writable { mode | 0o200 } else { mode & !0o222 });
    }
    #[cfg(not(unix))]
    perms.set_readonly(!writable);
    fs::set_permissions(path, perms)
}

fn set_read_only(dir: &Path) -> io::Result<()> {
    // Files first, so directories stay writable while we walk them.
    let mut dirs = Vec::new();
    walk(dir, &mut |p, is_dir| {
        if is_dir {
            dirs.push(p.to_path_buf());
            Ok(())
        } else {
            set_mode(p, false)
        }
    })?;
    // Windows directories cannot be read-only in a useful way.
    if cfg!(unix) {
        for d in dirs.iter().rev() {
            set_mode(d, false)?;
        }
    }
    Ok(())
}

/// Renames a core directory. macOS refuses to rename a directory the caller
/// cannot write, even within one parent, and installed cores are read-only,
/// so the top directory is made writable first and restored if the rename
/// fails.
fn rename_dir(from: &Path, to: &Path) -> io::Result<()> {
    if cfg!(unix) {
        set_mode(from, true)?;
    }
    fs::rename(from, to).inspect_err(|_| {
        if cfg!(unix) {
            let _ = set_mode(from, false);
        }
    })
}

fn make_writable(dir: &Path) -> io::Result<()> {
    if cfg!(unix) {
        set_mode(dir, true)?;
    }
    walk(dir, &mut |p, _| set_mode(p, true))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn fake_core(root: &Path, engine: &str, version: &str) -> PathBuf {
        let dir = root.join(format!("src-{engine}-{version}"));
        fs::create_dir_all(dir.join("lib")).unwrap();
        fs::write(dir.join("host"), "#!/bin/sh\n").unwrap();
        fs::write(dir.join("lib").join("engine.so"), "x").unwrap();
        fs::write(dir.join("core.json"), json!({ "engine": engine, "version": version, "host": "host" }).to_string()).unwrap();
        dir
    }

    fn reqs(v: Value) -> Vec<EngineRequirement> {
        parse_requirements(v.as_object().unwrap()).unwrap()
    }

    #[test]
    fn versions_compare_numerically_part_by_part() {
        let v = |s| EngineVersion::parse(s).unwrap();
        assert!(v("156.0.8078.129") > v("156.0.8078.99"));
        assert!(v("156.0.10000.1") > v("156.0.8078.200"));
        assert!(v("2.50") > v("2.9.9"));
        assert_eq!(v("1.0"), v("1.0.0"));
        assert!(EngineVersion::parse("156.beta").is_none());
    }

    #[test]
    fn resolves_newest_match_of_first_satisfiable_engine() {
        let tmp = tempdir();
        let staging = tmp.join("staging");
        let root = tmp.join("cores");
        let store = Store::new(vec![root.clone()]);
        for (engine, version) in [("chromium", "155.0.7000.10"), ("chromium", "156.0.8078.99"), ("chromium", "156.0.8078.129"), ("chromium", "157.0.1.1"), ("system", "2.50.6")] {
            store.install_dir(&fake_core(&staging, engine, version), &root).unwrap();
        }
        let pick = |v: Value| store.resolve(&reqs(v)).map(|c| format!("{}-{}", c.info.engine, c.info.version));

        // ^156 must not take 157, and must prefer .129 over .99.
        assert_eq!(pick(json!({ "chromium": "^156" })), Some("chromium-156.0.8078.129".into()));
        assert_eq!(pick(json!({ "chromium": ">=155" })), Some("chromium-157.0.1.1".into()));
        assert_eq!(pick(json!({ "chromium": "~155.0" })), Some("chromium-155.0.7000.10".into()));
        // Order of the engine object is preference order.
        assert_eq!(pick(json!({ "system": "*", "chromium": "*" })), Some("system-2.50.6".into()));
        assert_eq!(pick(json!({ "chromium": "^200", "system": "*" })), Some("system-2.50.6".into()));
        assert_eq!(pick(json!({ "chromium": "^200" })), None);
        assert!(parse_requirements(json!({}).as_object().unwrap()).is_err());
        assert!(parse_requirements(json!({ "chromium": 156 }).as_object().unwrap()).is_err());

        // A leased core cannot be removed until the lease is dropped.
        let leased = store
            .list()
            .into_iter()
            .find(|c| c.info.version == "157.0.1.1")
            .unwrap();
        let lease = leased.lease().unwrap();
        let busy = store.remove(&leased).unwrap_err();
        assert_eq!(busy.kind(), io::ErrorKind::ResourceBusy);
        assert!(leased.dir.join("core.json").is_file());
        drop(lease);
        store.remove(&leased).unwrap();
        assert!(!leased.dir.exists());
        assert!(leased.lease().is_err());

        // A revoked core is never chosen; the next best one in the root is.
        fs::write(root.join(REVOKED_FILE), json!(["chromium-156.0.8078.129"]).to_string()).unwrap();
        assert_eq!(pick(json!({ "chromium": "^156" })), Some("chromium-156.0.8078.99".into()));
        assert!(Store::is_revoked(&store.list().into_iter().find(|c| c.info.version == "156.0.8078.129").unwrap()));
    }

    #[test]
    fn a_revocation_in_any_root_applies_to_every_root() {
        // A per-machine core the user cannot remove, revoked by an update the
        // user ran into their own store, gives way to the user's patch.
        let tmp = tempdir();
        let (machine, user) = (tmp.join("machine"), tmp.join("user"));
        let store = Store::new(vec![machine.clone(), user.clone()]);
        store.install_dir(&fake_core(&tmp.join("s"), "chromium", "156.0.1.1"), &machine).unwrap();
        store.install_dir(&fake_core(&tmp.join("s"), "chromium", "156.0.2.1"), &user).unwrap();
        let req = parse_requirements(json!({ "chromium": "^156" }).as_object().unwrap()).unwrap();
        assert_eq!(store.resolve(&req).unwrap().dir, machine.join("chromium-156.0.1.1"));
        fs::write(user.join(REVOKED_FILE), json!(["chromium-156.0.1.1"]).to_string()).unwrap();
        assert_eq!(store.resolve(&req).unwrap().dir, user.join("chromium-156.0.2.1"));
    }

    #[test]
    fn install_replaces_atomically_and_leaves_core_read_only() {
        let tmp = tempdir();
        let root = tmp.join("cores");
        let store = Store::new(vec![root.clone()]);
        let src = fake_core(&tmp.join("s"), "chromium", "156.0.1.1");
        let core = store.install_dir(&src, &root).unwrap();
        assert_eq!(core.dir, root.join("chromium-156.0.1.1"));
        assert!(fs::metadata(core.dir.join("lib/engine.so")).unwrap().permissions().readonly());
        // Reinstalling the same version over a read-only core works.
        fs::write(src.join("lib/engine.so"), "new").unwrap();
        let again = store.install_dir(&src, &root).unwrap();
        assert_eq!(fs::read_to_string(again.dir.join("lib/engine.so")).unwrap(), "new");
        let names: Vec<_> = fs::read_dir(&root).unwrap().map(|e| e.unwrap()).filter(|e| e.path().is_dir()).map(|e| e.file_name()).collect();
        assert_eq!(names.len(), 1, "no staging or old directories left: {names:?}");
        store.remove(&again).unwrap();
        assert!(store.list().is_empty());
    }

    #[test]
    fn rejects_cores_whose_host_or_engine_escapes_the_core() {
        let tmp = tempdir();
        let dir = fake_core(&tmp, "chromium", "1.0");
        let set = |engine: &str, host: &str| {
            fs::write(dir.join("core.json"), json!({ "engine": engine, "version": "1.0", "host": host }).to_string()).unwrap();
            read_core(&dir).is_some()
        };
        assert!(set("chromium", "host"));
        assert!(!set("chromium", "../host"));
        assert!(!set("chromium", ""));
        assert!(!set("chromium", "lib"), "a directory is not a host");
        for engine in ["../../victim/tool", "/abs/path", "Chromium", "a/b", ""] {
            assert!(!set(engine, "host"), "engine {engine:?} must be refused");
        }
        #[cfg(unix)]
        {
            fs::write(tmp.join("outside"), "x").unwrap();
            std::os::unix::fs::symlink(tmp.join("outside"), dir.join("linked")).unwrap();
            assert!(!set("chromium", "linked"), "a host symlinked outside the core is refused");
            // Installing a core with an outside link fails, and leaves nothing.
            fs::write(dir.join("core.json"), json!({ "engine": "chromium", "version": "1.0", "host": "host" }).to_string()).unwrap();
            let root = tmp.join("cores");
            assert!(Store::new(vec![root.clone()]).install_dir(&dir, &root).is_err());
            fs::remove_file(dir.join("linked")).unwrap();
            std::os::unix::fs::symlink("lib/engine.so", dir.join("inner")).unwrap();
            let core = Store::new(vec![root.clone()]).install_dir(&dir, &root).unwrap();
            assert!(fs::symlink_metadata(core.dir.join("inner")).unwrap().file_type().is_symlink(), "inside links are kept");
        }
    }

    #[test]
    fn first_root_wins_and_staging_directories_are_ignored() {
        let tmp = tempdir();
        let (machine, user) = (tmp.join("machine"), tmp.join("user"));
        let store = Store::new(vec![machine.clone(), user.clone()]);
        store.install_dir(&fake_core(&tmp.join("s"), "chromium", "156.0.1.1"), &machine).unwrap();
        // A newer core in the per-user root must not win over the machine's.
        store.install_dir(&fake_core(&tmp.join("s"), "chromium", "156.9.0.0"), &user).unwrap();
        let pick = store.resolve(&reqs(json!({ "chromium": "^156" }))).unwrap();
        assert_eq!(pick.dir, machine.join("chromium-156.0.1.1"));
        // Only the user root has 157, so it is used.
        store.install_dir(&fake_core(&tmp.join("s"), "chromium", "157.0.0.1"), &user).unwrap();
        assert_eq!(store.resolve(&reqs(json!({ "chromium": "^157" }))).unwrap().info.version, "157.0.0.1");
        // A half-copied staging directory is not a core.
        let staging = machine.join(".chromium-158.0.0.1.installing");
        copy_tree(&fake_core(&tmp.join("s"), "chromium", "158.0.0.1"), &staging).unwrap();
        assert!(store.resolve(&reqs(json!({ "chromium": "^158" }))).is_none());
    }

    fn tempdir() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("neutron-manager-test-{}-{:?}", std::process::id(), std::thread::current().id()));
        if dir.exists() {
            make_writable(&dir).ok();
            fs::remove_dir_all(&dir).unwrap();
        }
        fs::create_dir_all(&dir).unwrap();
        dir
    }
}
