//! Helpers that build real signed manifests and real `.tar.gz` archives.

use crate::current_platform;
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};

pub struct Tmp(PathBuf);

impl Tmp {
    pub fn path(&self) -> &Path {
        &self.0
    }
    pub fn join(&self, p: impl AsRef<Path>) -> PathBuf {
        self.0.join(p)
    }
}

impl Drop for Tmp {
    fn drop(&mut self) {
        make_writable(&self.0);
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn make_writable(p: &Path) {
    let Ok(meta) = fs::symlink_metadata(p) else { return };
    if meta.file_type().is_symlink() {
        return;
    }
    let mut perms = meta.permissions();
    #[allow(clippy::permissions_set_readonly_false)]
    perms.set_readonly(false);
    let _ = fs::set_permissions(p, perms);
    if meta.is_dir() {
        for e in fs::read_dir(p).into_iter().flatten().flatten() {
            make_writable(&e.path());
        }
    }
}

pub fn tempdir() -> Tmp {
    crate::allow_file_urls(true);
    Tmp(tempfile::Builder::new().prefix("neutron-update-test-").tempdir().unwrap().keep())
}

pub fn manifest_json(channel: &str, serial: u64, expires: u64, cores: Vec<Value>) -> Vec<u8> {
    let m = json!({ "format": 1, "channel": channel, "serial": serial, "issued": expires.saturating_sub(7 * 24 * 60 * 60), "expires": expires, "cores": cores, "particles": [] });
    serde_json::to_vec_pretty(&m).unwrap()
}

pub fn core_release(engine: &str, version: &str, rollout: u8, insecure: bool) -> Value {
    let mut r = json!({
        "engine": engine,
        "version": version,
        "rollout": rollout,
        "archives": { current_platform(): { "url": "file:///nonexistent.tar.gz", "sha256": "0".repeat(64), "size": 3 } },
    });
    if insecure {
        r["insecure"] = true.into();
        r["advisory"] = "CVE-2026-0001".into();
    }
    r
}

pub enum E<'a> {
    File(&'a str, &'a [u8], u32),
    Dir(&'a str),
    Symlink(&'a str, &'a str),
    HardLink(&'a str, &'a str),
    CharDevice(&'a str),
}

/// A `.tar.gz` with the given entries. Names are written into the header
/// raw, so unsafe names such as `../x` and `/etc/x` can be produced.
pub fn tar_gz(entries: &[E]) -> Vec<u8> {
    let gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    let mut b = tar::Builder::new(gz);
    for e in entries {
        let mut h = tar::Header::new_ustar();
        let (name, data): (&str, &[u8]) = match e {
            E::File(n, d, mode) => {
                h.set_entry_type(tar::EntryType::Regular);
                h.set_mode(*mode);
                (n, d)
            }
            E::Dir(n) => {
                h.set_entry_type(tar::EntryType::Directory);
                h.set_mode(0o755);
                (n, &[])
            }
            E::Symlink(n, t) | E::HardLink(n, t) => {
                h.set_entry_type(if matches!(e, E::Symlink(..)) { tar::EntryType::Symlink } else { tar::EntryType::Link });
                h.set_mode(0o777);
                let raw = &mut h.as_old_mut().linkname;
                raw[..t.len()].copy_from_slice(t.as_bytes());
                (n, &[])
            }
            E::CharDevice(n) => {
                h.set_entry_type(tar::EntryType::Char);
                h.set_mode(0o666);
                (n, &[])
            }
        };
        let raw = &mut h.as_old_mut().name;
        raw[..name.len()].copy_from_slice(name.as_bytes());
        h.set_size(data.len() as u64);
        h.set_cksum();
        b.append(&h, data).unwrap();
    }
    b.into_inner().unwrap().finish().unwrap()
}

/// Archive contents of a minimal valid core.
pub fn core_entries<'a>(core_json: &'a str) -> Vec<E<'a>> {
    vec![
        E::File("core.json", core_json.as_bytes(), 0o644),
        E::File("host", b"#!/bin/sh\n", 0o755),
        E::Dir("lib/"),
        E::File("lib/engine.so", b"engine", 0o644),
    ]
}

pub fn file_url(p: &Path) -> String {
    let s = p.to_string_lossy().replace('\\', "/");
    if s.starts_with('/') {
        format!("file://{s}")
    } else {
        format!("file:///{s}")
    }
}
