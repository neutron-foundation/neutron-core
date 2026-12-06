//! Package channels: release channels that an app (a package `neutron
//! build` made) names for itself, rather than the user. A core installed
//! from one is recorded in its store root's [`SOURCES_FILE`] with the
//! channel, so `neutron update` keeps it updated from that channel. The
//! channel speaks only for the cores it installed: it may update, roll
//! back, and revoke those, and nothing else.

use crate::{with_metadata_lock, write_atomic};
use neutron_manager::InstalledCore;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::Path;

/// Maps core directory names to the package channel that installed them.
pub const SOURCES_FILE: &str = "sources.json";

/// A package channel: its server, the keys trusted to sign it (hex), and
/// the channel name. Two channels with the same name on other servers or
/// with other keys are different channels.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct PackageSource {
    pub url: String,
    pub keys: Vec<String>,
    pub channel: String,
}

impl PackageSource {
    /// Keys lowercase and sorted, so the same channel always compares and
    /// names its state the same way.
    pub fn new(url: String, keys: impl IntoIterator<Item = String>, channel: String) -> PackageSource {
        let mut keys: Vec<String> = keys.into_iter().map(|k| k.to_ascii_lowercase()).collect();
        keys.sort();
        keys.dedup();
        PackageSource { url, keys, channel }
    }

    /// The file name of this channel's anti-rollback state (see
    /// [`crate::accept_manifest`]), kept apart from every other channel's.
    pub fn state_name(&self) -> String {
        format!("{}.{}.state.json", self.channel, self.id())
    }

    /// 16 hex characters that name this channel apart from every other.
    pub fn id(&self) -> String {
        let id = Sha256::digest(format!("{}\0{}\0{}", self.url, self.keys.join(","), self.channel));
        hex::encode(id)[..16].to_owned()
    }

    pub fn manifest_url(&self) -> String {
        format!("{}/{}.json", self.url.trim_end_matches('/'), self.channel)
    }
}

fn read_sources(root: &Path) -> BTreeMap<String, PackageSource> {
    fs::read(root.join(SOURCES_FILE)).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

fn write_sources(root: &Path, sources: &BTreeMap<String, PackageSource>) -> io::Result<()> {
    write_atomic(&root.join(SOURCES_FILE), &serde_json::to_vec_pretty(sources).expect("map serializes"))
}

/// Records that the core `dir_name` in `root` came from `source`, and from
/// no channel of the user's.
pub fn record_source(root: &Path, dir_name: &str, source: &PackageSource) -> io::Result<()> {
    with_metadata_lock(root, || {
        forget_channel_unlocked(root, dir_name)?;
        let mut sources = read_sources(root);
        if sources.get(dir_name) == Some(source) {
            return Ok(());
        }
        sources.insert(dir_name.to_owned(), source.clone());
        write_sources(root, &sources)
    })
}

/// Forgets where the core `dir_name` in `root` came from, for a core that
/// was removed or replaced by hand, so no channel adopts a later core of
/// the same name.
pub fn forget_core(root: &Path, dir_name: &str) -> io::Result<()> {
    with_metadata_lock(root, || {
        forget_source_unlocked(root, dir_name)?;
        forget_channel_unlocked(root, dir_name)
    })
}

/// [`forget_core`] for an installed (or just removed) core.
pub(crate) fn forget_core_of(core: &InstalledCore) -> io::Result<()> {
    match core.dir.parent() {
        Some(root) => forget_core(root, &InstalledCore::dir_name(&core.info)),
        None => Ok(()),
    }
}

pub(crate) fn forget_source_unlocked(root: &Path, dir_name: &str) -> io::Result<()> {
    let mut sources = read_sources(root);
    if sources.remove(dir_name).is_none() {
        return Ok(());
    }
    write_sources(root, &sources)
}

fn forget_channel_unlocked(root: &Path, dir_name: &str) -> io::Result<()> {
    let mut channels = crate::policy::read_channels(root);
    if channels.remove(dir_name).is_none() {
        return Ok(());
    }
    crate::policy::write_channels(root, &channels)
}

/// The package channel an installed core came from, if any.
pub fn core_source(core: &InstalledCore) -> Option<PackageSource> {
    let root = core.dir.parent()?;
    read_sources(root).remove(&InstalledCore::dir_name(&core.info))
}

/// The package channels the installed cores came from, sorted and without
/// duplicates.
pub fn sources_in_use(installed: &[InstalledCore]) -> Vec<PackageSource> {
    let mut out: Vec<PackageSource> = installed.iter().filter_map(core_source).collect();
    out.sort();
    out.dedup();
    out
}
