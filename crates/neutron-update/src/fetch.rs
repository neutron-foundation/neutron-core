//! Downloading, verifying, safely extracting, and installing archives.

use crate::manifest::{file_urls_allowed, Archive, CoreRelease, Manifest, ParticleRelease};
use crate::{accept_manifest, Error, PublicKey, Result};
use neutron_manager::{read_core, InstalledCore, Store};
use sha2::{Digest, Sha256};
use std::fs;
use std::io::{self, BufReader, Read, Seek, Write};
use std::path::{Component, Path, PathBuf};
use std::time::Duration;
use tempfile::NamedTempFile;

/// Largest manifest file [`fetch_manifest`] reads.
const MAX_MANIFEST: u64 = 16 << 20;

/// Whole-request limit for manifests and signature files.
const MANIFEST_TIMEOUT: Duration = Duration::from_secs(120);
/// Whole-request limit for archives; cores are hundreds of megabytes.
const ARCHIVE_TIMEOUT: Duration = Duration::from_secs(60 * 60);

/// Opens a URL for reading. `total` bounds the whole request, body
/// included, so a server that stops sending cannot stall the updater.
fn open_url(url: &str, total: Duration) -> Result<Box<dyn Read>> {
    if url.starts_with("https://") {
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .https_only(true)
            .timeout_connect(Some(Duration::from_secs(30)))
            .timeout_recv_response(Some(Duration::from_secs(60)))
            .timeout_recv_body(Some(total))
            .timeout_global(Some(total))
            .build()
            .into();
        let response = agent.get(url).call().map_err(|e| Error::Download(format!("{url}: {e}")))?;
        Ok(Box::new(response.into_body().into_reader()))
    } else if let Some(path) = file_url_path(url).filter(|_| file_urls_allowed()) {
        Ok(Box::new(fs::File::open(&path).map_err(|e| Error::Download(format!("{}: {e}", path.display())))?))
    } else {
        Err(Error::UnsupportedUrl(url.into()))
    }
}

/// `file:///abs/path` (or `file://localhost/abs/path`) to a path. No
/// percent-decoding: test and local mirrors use plain paths.
fn file_url_path(url: &str) -> Option<PathBuf> {
    let rest = url.strip_prefix("file://")?;
    let rest = rest.strip_prefix("localhost").unwrap_or(rest);
    if !rest.starts_with('/') {
        return None;
    }
    // file:///C:/dir on Windows.
    if cfg!(windows) && rest.as_bytes().get(2) == Some(&b':') {
        return Some(PathBuf::from(&rest[1..]));
    }
    Some(PathBuf::from(rest))
}

/// Reads a whole URL into memory, refusing more than `max` bytes.
pub fn fetch_bytes(url: &str, max: u64) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    open_url(url, MANIFEST_TIMEOUT)?.take(max + 1).read_to_end(&mut out).map_err(|e| Error::Download(format!("{url}: {e}")))?;
    if out.len() as u64 > max {
        return Err(Error::Download(format!("{url}: larger than {max} bytes")));
    }
    Ok(out)
}

/// Fetches `manifest_url` and its detached signature at `<manifest_url>.sig`,
/// then [`accept_manifest`]s it against `state_file`.
pub fn fetch_manifest(manifest_url: &str, trusted: &[PublicKey], channel: &str, now: u64, state_file: &Path) -> Result<Manifest> {
    let manifest = fetch_bytes(manifest_url, MAX_MANIFEST)?;
    let signature = fetch_bytes(&format!("{manifest_url}.sig"), crate::keys::MAX_SIGNATURE_FILE as u64)?;
    accept_manifest(&manifest, &signature, trusted, channel, now, state_file)
}

/// Creates `work_dir` if needed and checks that only this user can write
/// it. Downloads and extracted trees live there between verification and
/// install, so another user who can write it could swap them.
fn private_work_dir(work_dir: &Path) -> Result<tempfile::TempDir> {
    crate::create_private_dir(work_dir)?;
    // tempdir_in creates a fresh 0700 directory owned by this user.
    let work = tempfile::Builder::new().prefix(".neutron-update-").tempdir_in(work_dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let parent = fs::metadata(work_dir)?;
        let mine = fs::metadata(work.path())?;
        // Owned by this user (or root) and not writable by group or others,
        // so nobody else can rename our directory away and put theirs there.
        if (parent.uid() != mine.uid() && parent.uid() != 0) || parent.mode() & 0o022 != 0 {
            return Err(Error::Io(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("{}: work directory must be owned by this user and not writable by others", work_dir.display()),
            )));
        }
    }
    Ok(work)
}

/// Downloads an archive into a temporary file in `work_dir`, streaming it
/// through SHA-256, and returns it only if both size and hash match. The
/// file is deleted when the returned value is dropped, and on every error.
/// Read the result through its handle ([`NamedTempFile::as_file`]), not by
/// path, so what is read is what was verified.
pub fn download_verified(archive: &Archive, work_dir: &Path) -> Result<NamedTempFile> {
    download_verified_with(archive, work_dir, &mut |_, _| true)
}

/// [`download_verified`], calling `progress(downloaded, total)` after each
/// chunk; when it returns false, stops with [`Error::Cancelled`].
pub fn download_verified_with(archive: &Archive, work_dir: &Path, progress: &mut dyn FnMut(u64, u64) -> bool) -> Result<NamedTempFile> {
    fs::create_dir_all(work_dir)?;
    let mut file = tempfile::Builder::new().prefix(".neutron-download-").tempfile_in(work_dir)?;
    // Read at most one byte past the expected size, so an endless or
    // oversized response stops early.
    let mut reader = open_url(&archive.url, ARCHIVE_TIMEOUT)?.take(archive.size.saturating_add(1));
    let mut hasher = Sha256::new();
    let mut total: u64 = 0;
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = reader.read(&mut buf).map_err(|e| Error::Download(format!("{}: {e}", archive.url)))?;
        if n == 0 {
            break;
        }
        total += n as u64;
        hasher.update(&buf[..n]);
        file.write_all(&buf[..n])?;
        if !progress(total.min(archive.size), archive.size) {
            return Err(Error::Cancelled);
        }
    }
    if total != archive.size {
        // `total` is at most size + 1 here; report it as "more than".
        return Err(Error::SizeMismatch { expected: archive.size, actual: total });
    }
    let actual = hex::encode(hasher.finalize());
    if actual != archive.sha256 {
        return Err(Error::HashMismatch { expected: archive.sha256.clone(), actual });
    }
    file.as_file().sync_all()?;
    Ok(file)
}

/// Extracts a `.tar.gz` into `dest`, which must not exist yet. Accepts only
/// regular files, directories, and relative symlinks that stay inside
/// `dest`; refuses absolute paths, `..` components, entries below a
/// symlink, hard links, devices, FIFOs, and duplicate files. File modes are
/// normalized to 0644, or 0755 if any execute bit is set. On error `dest` is
/// removed.
pub fn extract_tar_gz(archive: &Path, dest: &Path) -> Result<()> {
    extract_file(&fs::File::open(archive)?, dest)
}

/// [`extract_tar_gz`] from an open file, read from its start.
fn extract_file(archive: &fs::File, dest: &Path) -> Result<()> {
    fs::create_dir(dest)?;
    let result = extract_into(archive, dest);
    if result.is_err() {
        let _ = fs::remove_dir_all(dest);
    }
    result
}

fn extract_into(archive: &fs::File, dest: &Path) -> Result<()> {
    let mut archive = archive.try_clone()?;
    archive.rewind()?;
    let gz = flate2::read::GzDecoder::new(BufReader::new(archive));
    let mut tar = tar::Archive::new(gz);
    for entry in tar.entries()? {
        let mut entry = entry?;
        let kind = entry.header().entry_type();
        let raw = entry.path()?.into_owned();
        let unsafe_entry = |why: &str| Error::UnsafeArchive(format!("{}: {why}", raw.display()));
        let rel = safe_relative(&raw).ok_or_else(|| unsafe_entry("absolute path or `..`"))?;
        if rel.as_os_str().is_empty() {
            if kind.is_dir() {
                continue; // "./"
            }
            return Err(unsafe_entry("empty path"));
        }
        // Nothing may be written through a symlink, or a link could point
        // the write outside `dest`.
        let mut ancestor = dest.to_path_buf();
        for part in rel.iter() {
            ancestor.push(part);
            match fs::symlink_metadata(&ancestor) {
                Ok(m) if m.file_type().is_symlink() => return Err(unsafe_entry("path goes through a symlink")),
                Ok(_) => {}
                Err(_) => break,
            }
        }
        let target = dest.join(&rel);
        let parent = target.parent().expect("target is inside dest");
        match kind {
            tar::EntryType::Directory => fs::create_dir_all(&target)?,
            tar::EntryType::Regular | tar::EntryType::Continuous => {
                fs::create_dir_all(parent)?;
                // create_new never follows or replaces an existing entry.
                let mut file = fs::OpenOptions::new().write(true).create_new(true).open(&target).map_err(|e| {
                    if e.kind() == io::ErrorKind::AlreadyExists {
                        unsafe_entry("duplicate entry")
                    } else {
                        e.into()
                    }
                })?;
                io::copy(&mut entry, &mut file)?;
                let executable = entry.header().mode().map(|m| m & 0o111 != 0).unwrap_or(false);
                set_file_mode(&file, executable)?;
            }
            tar::EntryType::Symlink => {
                let link = entry.link_name()?.ok_or_else(|| unsafe_entry("symlink without target"))?.into_owned();
                if !symlink_stays_inside(&rel, &link) {
                    return Err(unsafe_entry(&format!("symlink to {} leaves the archive", link.display())));
                }
                fs::create_dir_all(parent)?;
                make_symlink(&link, &target).map_err(|e| {
                    if e.kind() == io::ErrorKind::AlreadyExists {
                        unsafe_entry("duplicate entry")
                    } else {
                        e.into()
                    }
                })?;
            }
            // Metadata entries; the tar crate normally folds them into the
            // next entry.
            tar::EntryType::XGlobalHeader | tar::EntryType::XHeader | tar::EntryType::GNULongName | tar::EntryType::GNULongLink => {}
            other => return Err(unsafe_entry(&format!("unsupported entry type {other:?}"))),
        }
    }
    Ok(())
}

/// The path without `.` components, or `None` if it is absolute or has `..`.
fn safe_relative(path: &Path) -> Option<PathBuf> {
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            Component::Normal(p) => out.push(p),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    Some(out)
}

/// A symlink target is allowed if it is relative, its `..` components all
/// come first, and there are no more of them than directories above the
/// link. Since `..` after a name could climb out of a directory reached
/// through another symlink, that form is refused.
fn symlink_stays_inside(link_path: &Path, target: &Path) -> bool {
    let depth = link_path.components().count().saturating_sub(1);
    let mut ups = 0;
    let mut seen_name = false;
    for c in target.components() {
        match c {
            Component::ParentDir if !seen_name => ups += 1,
            Component::Normal(_) => seen_name = true,
            Component::CurDir => {}
            _ => return false,
        }
    }
    (seen_name || ups > 0 || target.as_os_str() == ".") && ups <= depth
}

#[cfg(unix)]
fn make_symlink(target: &Path, link: &Path) -> io::Result<()> {
    std::os::unix::fs::symlink(target, link)
}
#[cfg(not(unix))]
fn make_symlink(_target: &Path, link: &Path) -> io::Result<()> {
    Err(io::Error::new(io::ErrorKind::Unsupported, format!("{}: symlinks in archives are not supported on this platform", link.display())))
}

#[cfg(unix)]
fn set_file_mode(file: &fs::File, executable: bool) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    file.set_permissions(fs::Permissions::from_mode(if executable { 0o755 } else { 0o644 }))
}
#[cfg(not(unix))]
fn set_file_mode(_file: &fs::File, _executable: bool) -> io::Result<()> {
    Ok(())
}

/// Downloads, verifies, and installs a core release into `root` (one of the
/// store's roots) through [`Store::install_dir`], and records that it came
/// from `channel` (see [`crate::core_channel`]) if one is given. Without
/// one, `neutron update` treats it as installed by hand. Refuses insecure releases
/// and archives whose `core.json` names another engine or version.
/// Temporary files go in a fresh directory under `work_dir` that is removed
/// on every path.
pub fn install_core(store: &Store, root: &Path, release: &CoreRelease, channel: Option<&str>, platform: &str, work_dir: &Path) -> Result<InstalledCore> {
    install_core_with(store, root, release, channel, platform, work_dir, &mut |_, _| true)
}

/// [`install_core`], calling `progress(downloaded, total)` as the archive
/// downloads; when it returns false, stops with [`Error::Cancelled`].
pub fn install_core_with(
    store: &Store,
    root: &Path,
    release: &CoreRelease,
    channel: Option<&str>,
    platform: &str,
    work_dir: &Path,
    progress: &mut dyn FnMut(u64, u64) -> bool,
) -> Result<InstalledCore> {
    if release.insecure {
        return Err(Error::Insecure { release: release.label(), advisory: release.advisory.clone() });
    }
    let archive = release
        .archives
        .get(platform)
        .ok_or_else(|| Error::NoArchive { release: release.label(), platform: platform.into() })?;
    let work = private_work_dir(work_dir)?;
    let file = download_verified_with(archive, work.path(), progress)?;
    let extracted = work.path().join("core");
    extract_file(file.as_file(), &extracted)?;
    drop(file);
    let core = read_core(&extracted).ok_or_else(|| Error::ContentMismatch("no valid core.json at the archive root".into()))?;
    if core.info.engine != release.engine || core.info.version != release.version {
        return Err(Error::ContentMismatch(format!(
            "core.json says {}-{}, the release is {}",
            core.info.engine,
            core.info.version,
            release.label()
        )));
    }
    let installed = store.install_dir(&extracted, root)?;
    if let Some(channel) = channel {
        // A channel the user chose installed it, not a package's.
        crate::policy::record_channel(root, &release.label(), channel)?;
    }
    Ok(installed)
}

/// Downloads, verifies, and installs a particle release as the new
/// directory `dest` (for example `<data>/particles/<id>/versions/<version>`),
/// which must not exist. The archive root must hold a `particle.json` whose
/// `id` and `version` match the release. `prepare` runs on the extracted
/// tree before it is renamed into place, so nothing sees `dest` unfinished.
pub fn install_particle(release: &ParticleRelease, dest: &Path, work_dir: &Path, prepare: impl FnOnce(&Path) -> Result<()>) -> Result<()> {
    if !crate::usage::valid_id(&release.id) {
        return Err(Error::InvalidParticleId(release.id.clone()));
    }
    if fs::symlink_metadata(dest).is_ok() {
        return Err(Error::Io(io::Error::new(io::ErrorKind::AlreadyExists, format!("{} exists", dest.display()))));
    }
    let parent = dest.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    crate::create_private_dir(parent)?;
    let work = private_work_dir(work_dir)?;
    let file = download_verified(&release.archive, work.path())?;
    // Staging lives beside `dest` so the final rename stays on one
    // filesystem; its dot name keeps listings from seeing it.
    let staging = tempfile::Builder::new().prefix(".neutron-particle-").tempdir_in(parent)?;
    let new = staging.path().join("new");
    extract_file(file.as_file(), &new)?;
    drop(file);
    let manifest: serde_json::Value = fs::read(new.join("particle.json"))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .ok_or_else(|| Error::ContentMismatch("no valid particle.json at the archive root".into()))?;
    if manifest.get("id").and_then(|v| v.as_str()) != Some(release.id.as_str()) {
        return Err(Error::ContentMismatch(format!("particle.json id is not {:?}", release.id)));
    }
    if manifest.get("version").and_then(|v| v.as_str()) != Some(release.version.as_str()) {
        return Err(Error::ContentMismatch(format!("particle.json version is not {:?}", release.version)));
    }
    prepare(&new)?;
    fs::rename(&new, dest)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::*;
    use crate::{current_platform, sha256_of};

    fn archive_for(tmp: &Tmp, name: &str, bytes: &[u8]) -> Archive {
        let path = tmp.join(name);
        fs::write(&path, bytes).unwrap();
        Archive { url: file_url(&path), sha256: sha256_of(bytes), size: bytes.len() as u64 }
    }

    fn leftovers(dir: &Path) -> Vec<String> {
        fs::read_dir(dir).map(|r| r.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect()).unwrap_or_default()
    }

    fn extract(entries: &[E]) -> (Tmp, Result<()>) {
        let tmp = tempdir();
        fs::write(tmp.join("a.tar.gz"), tar_gz(entries)).unwrap();
        let r = extract_tar_gz(&tmp.join("a.tar.gz"), &tmp.join("out"));
        (tmp, r)
    }

    #[test]
    fn downloads_and_verifies() {
        let tmp = tempdir();
        let a = archive_for(&tmp, "a.bin", b"hello");
        let work = tmp.join("work");
        let f = download_verified(&a, &work).unwrap();
        assert_eq!(fs::read(f.path()).unwrap(), b"hello");
        drop(f);
        assert!(leftovers(&work).is_empty());
    }

    #[test]
    fn reports_progress_and_stops_when_cancelled() {
        let tmp = tempdir();
        // Three chunks of the 64 KiB read buffer.
        let bytes = vec![7u8; 3 * 64 * 1024];
        let a = archive_for(&tmp, "a.bin", &bytes);
        let work = tmp.join("work");
        let mut seen = Vec::new();
        download_verified_with(&a, &work, &mut |done, total| {
            seen.push((done, total));
            true
        })
        .unwrap();
        assert_eq!(seen.last(), Some(&(bytes.len() as u64, bytes.len() as u64)));
        assert!(seen.len() >= 2 && seen.windows(2).all(|w| w[0].0 < w[1].0), "{seen:?}");
        let mut calls = 0;
        let r = download_verified_with(&a, &work, &mut |_, _| {
            calls += 1;
            false
        });
        assert!(matches!(r, Err(Error::Cancelled)));
        assert_eq!(calls, 1);
        assert!(leftovers(&work).is_empty());
    }

    #[test]
    fn rejects_hash_mismatch_and_cleans_up() {
        let tmp = tempdir();
        let mut a = archive_for(&tmp, "a.bin", b"hello");
        a.sha256 = sha256_of(b"hellp");
        let work = tmp.join("work");
        assert!(matches!(download_verified(&a, &work), Err(Error::HashMismatch { .. })));
        assert!(leftovers(&work).is_empty());
    }

    #[test]
    fn rejects_size_mismatch_and_cleans_up() {
        let tmp = tempdir();
        let work = tmp.join("work");
        for size in [4, 6, 1 << 40] {
            let mut a = archive_for(&tmp, "a.bin", b"hello");
            a.size = size;
            assert!(matches!(download_verified(&a, &work), Err(Error::SizeMismatch { .. })), "size {size}");
        }
        assert!(leftovers(&work).is_empty());
    }

    #[test]
    fn rejects_plain_http_and_other_schemes() {
        let tmp = tempdir();
        for url in ["http://example.com/a.tar.gz", "ftp://example.com/a", "file://relative/path"] {
            let a = Archive { url: url.into(), sha256: "0".repeat(64), size: 1 };
            assert!(matches!(download_verified(&a, tmp.path()), Err(Error::UnsupportedUrl(_))), "{url}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn refuses_a_work_dir_others_can_write() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempdir();
        let shared = tmp.join("shared");
        fs::create_dir(&shared).unwrap();
        fs::set_permissions(&shared, fs::Permissions::from_mode(0o777)).unwrap();
        let a = core_archive(&tmp, "chromium", "156.0.1.1");
        let release = release("chromium", "156.0.1.1", a);
        let store = Store::new(vec![tmp.join("cores")]);
        let err = install_core(&store, &tmp.join("cores"), &release, Some("stable"), current_platform(), &shared).unwrap_err();
        assert!(matches!(err, Error::Io(ref e) if e.kind() == io::ErrorKind::PermissionDenied), "{err}");
        assert!(store.list().is_empty());
        fs::set_permissions(&shared, fs::Permissions::from_mode(0o700)).unwrap();
        install_core(&store, &tmp.join("cores"), &release, Some("stable"), current_platform(), &shared).unwrap();
    }

    // Symlinks in archives are refused on Windows by design.
    #[cfg(not(unix))]
    #[test]
    fn refuses_symlinks_on_windows() {
        let (_tmp, r) = extract(&[E::Dir("A/"), E::Symlink("Current", "A")]);
        assert!(matches!(r, Err(Error::Io(ref e)) if e.kind() == io::ErrorKind::Unsupported), "{r:?}");
    }

    #[cfg(unix)]
    #[test]
    fn extracts_files_dirs_and_inner_symlinks() {
        let (tmp, r) = extract(&[
            E::Dir("./"),
            E::Dir("Foo.framework/Versions/A/"),
            E::File("Foo.framework/Versions/A/Foo", b"bin", 0o755),
            E::Symlink("Foo.framework/Versions/Current", "A"),
            E::Symlink("Foo.framework/Foo", "Versions/Current/Foo"),
            E::Symlink("lib/up", "../Foo.framework"),
            E::File("./readme", b"hi", 0o4755),
        ]);
        r.unwrap();
        let out = tmp.join("out");
        assert_eq!(fs::read(out.join("Foo.framework/Foo")).unwrap(), b"bin");
        assert_eq!(fs::read(out.join("lib/up/Versions/A/Foo")).unwrap(), b"bin");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            // setuid is dropped.
            assert_eq!(fs::metadata(out.join("readme")).unwrap().permissions().mode() & 0o7777, 0o755);
        }
    }

    #[test]
    fn rejects_parent_dir_paths() {
        for name in ["../evil", "a/../../evil", "a/../b"] {
            let (tmp, r) = extract(&[E::File(name, b"x", 0o644)]);
            assert!(matches!(r, Err(Error::UnsafeArchive(_))), "{name}");
            assert!(!tmp.join("evil").exists());
            assert!(!tmp.join("out").exists(), "dest removed on failure");
        }
    }

    #[test]
    fn rejects_absolute_paths() {
        let tmp = tempdir();
        let abs = tmp.join("abs-target");
        let name = abs.to_string_lossy().into_owned();
        fs::write(tmp.join("a.tar.gz"), tar_gz(&[E::File(&name, b"x", 0o644)])).unwrap();
        let r = extract_tar_gz(&tmp.join("a.tar.gz"), &tmp.join("out"));
        assert!(matches!(r, Err(Error::UnsafeArchive(_))), "{r:?}");
        assert!(!abs.exists());
        let (_tmp, r) = extract(&[E::File("/etc/neutron-evil", b"x", 0o644)]);
        assert!(matches!(r, Err(Error::UnsafeArchive(_))));
    }

    #[test]
    fn rejects_symlinks_pointing_outside() {
        for (link, target) in [("evil", "/etc/passwd"), ("evil", ".."), ("a/evil", "../.."), ("evil", "x/../../y"), ("a/evil", "b/../../.."), ("evil", "")] {
            let (_tmp, r) = extract(&[E::Symlink(link, target)]);
            assert!(matches!(r, Err(Error::UnsafeArchive(_))), "{link} -> {target}: {r:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn rejects_writing_through_a_symlink() {
        // `dot -> .` is inside, but `dot/../x` would not be, and a later
        // entry must never be written through a link anyway.
        let (tmp, r) = extract(&[E::Symlink("dot", "."), E::File("dot/x", b"x", 0o644)]);
        assert!(matches!(r, Err(Error::UnsafeArchive(_))), "{r:?}");
        assert!(!tmp.join("x").exists());
        // A link and then a file of the same name: never overwrite.
        let (_tmp, r) = extract(&[E::Symlink("f", "g"), E::File("f", b"x", 0o644)]);
        assert!(matches!(r, Err(Error::UnsafeArchive(_))), "{r:?}");
    }

    #[test]
    fn rejects_devices_and_hard_links() {
        let (_tmp, r) = extract(&[E::CharDevice("null")]);
        assert!(matches!(r, Err(Error::UnsafeArchive(_))));
        let (_tmp, r) = extract(&[E::File("a", b"x", 0o644), E::HardLink("b", "a")]);
        assert!(matches!(r, Err(Error::UnsafeArchive(_))));
    }

    fn core_archive(tmp: &Tmp, engine: &str, version: &str) -> Archive {
        let json = format!(r#"{{"engine":"{engine}","version":"{version}","host":"host"}}"#);
        archive_for(tmp, &format!("{engine}-{version}.tar.gz"), &tar_gz(&core_entries(&json)))
    }

    fn release(engine: &str, version: &str, archive: Archive) -> CoreRelease {
        CoreRelease {
            engine: engine.into(),
            version: version.into(),
            archives: [(current_platform().to_string(), archive)].into(),
            rollout: 100,
            insecure: false,
            advisory: None,
        }
    }

    #[test]
    fn installs_a_verified_core() {
        let tmp = tempdir();
        let root = tmp.join("cores");
        let store = Store::new(vec![root.clone()]);
        let rel = release("chromium", "156.0.1.1", core_archive(&tmp, "chromium", "156.0.1.1"));
        let work = tmp.join("work");
        let core = install_core(&store, &root, &rel, Some("stable"), current_platform(), &work).unwrap();
        assert_eq!(core.dir, root.join("chromium-156.0.1.1"));
        assert_eq!(fs::read(core.dir.join("lib/engine.so")).unwrap(), b"engine");
        assert!(leftovers(&work).is_empty());
    }

    #[test]
    fn never_installs_unverified_mismatched_or_insecure_cores() {
        let tmp = tempdir();
        let root = tmp.join("cores");
        let store = Store::new(vec![root.clone()]);
        let work = tmp.join("work");
        let platform = current_platform();

        let mut bad_hash = release("chromium", "156.0.1.1", core_archive(&tmp, "chromium", "156.0.1.1"));
        bad_hash.archives.get_mut(platform).unwrap().sha256 = sha256_of(b"other");
        assert!(matches!(install_core(&store, &root, &bad_hash, Some("stable"), platform, &work), Err(Error::HashMismatch { .. })));

        // A validly hashed archive for 156.0.1.1 listed as 156.0.9.9.
        let lying = release("chromium", "156.0.9.9", core_archive(&tmp, "chromium", "156.0.1.1"));
        assert!(matches!(install_core(&store, &root, &lying, Some("stable"), platform, &work), Err(Error::ContentMismatch(_))));

        let mut insecure = release("chromium", "156.0.1.1", core_archive(&tmp, "chromium", "156.0.1.1"));
        insecure.insecure = true;
        assert!(matches!(install_core(&store, &root, &insecure, Some("stable"), platform, &work), Err(Error::Insecure { .. })));

        let unsafe_tar = tar_gz(&[E::File("core.json", b"{}", 0o644), E::Symlink("x", "/etc")]);
        let unsafe_rel = release("chromium", "156.0.1.1", archive_for(&tmp, "u.tar.gz", &unsafe_tar));
        assert!(matches!(install_core(&store, &root, &unsafe_rel, Some("stable"), platform, &work), Err(Error::UnsafeArchive(_))));

        assert!(matches!(install_core(&store, &root, &bad_hash, Some("stable"), "plan9-mips", &work), Err(Error::NoArchive { .. })));
        assert!(store.list().is_empty());
        assert!(leftovers(&work).is_empty(), "{:?}", leftovers(&work));
        assert!(leftovers(&root).is_empty(), "{:?}", leftovers(&root));
    }

    #[test]
    fn installs_a_particle_version() {
        let tmp = tempdir();
        let versions = tmp.join("versions");
        let work = tmp.join("work");
        let make = |version: &str, id: &str| {
            let json = format!(r#"{{"id":"{id}","version":"{version}"}}"#);
            let bytes = tar_gz(&[E::File("particle.json", json.as_bytes(), 0o644), E::File("app/index.html", version.as_bytes(), 0o644)]);
            ParticleRelease { id: "com.example.chat".into(), version: version.into(), archive: archive_for(&tmp, &format!("p-{version}.tar.gz"), &bytes) }
        };
        let ok = |_: &Path| Ok(());
        install_particle(&make("1.0.0", "com.example.chat"), &versions.join("1.0.0"), &work, |dir| {
            fs::write(dir.join("marker"), "prepared")?;
            Ok(())
        })
        .unwrap();
        assert_eq!(fs::read_to_string(versions.join("1.0.0/marker")).unwrap(), "prepared");
        // An existing version is never replaced.
        assert!(matches!(install_particle(&make("1.0.0", "com.example.chat"), &versions.join("1.0.0"), &work, ok), Err(Error::Io(_))));
        let wrong = make("2.0.0", "com.evil.chat");
        assert!(matches!(install_particle(&wrong, &versions.join("2.0.0"), &work, ok), Err(Error::ContentMismatch(_))));
        let mut relabeled = make("1.0.0", "com.example.chat");
        relabeled.version = "9.9.9".into();
        assert!(matches!(install_particle(&relabeled, &versions.join("9.9.9"), &work, ok), Err(Error::ContentMismatch(_))));
        // A failing prepare leaves nothing.
        let refused = install_particle(&make("1.1.0", "com.example.chat"), &versions.join("1.1.0"), &work, |_| Err(Error::ContentMismatch("no".into())));
        assert!(matches!(refused, Err(Error::ContentMismatch(_))));
        assert_eq!(leftovers(&versions), vec!["1.0.0".to_string()]);
        assert!(leftovers(&work).is_empty());
    }

    #[test]
    fn fetches_and_accepts_a_manifest_from_a_url() {
        let tmp = tempdir();
        let key = crate::SecretKey::generate();
        let m = manifest_json("stable", 3, 86_400, vec![]);
        fs::write(tmp.join("stable.json"), &m).unwrap();
        fs::write(tmp.join("stable.json.sig"), crate::sign_manifest(&m, &[&key])).unwrap();
        let url = file_url(&tmp.join("stable.json"));
        let state = tmp.join("state/stable.json");
        assert_eq!(fetch_manifest(&url, &[key.public()], "stable", 1, &state).unwrap().serial, 3);
        assert!(matches!(fetch_manifest(&url, &[crate::SecretKey::generate().public()], "stable", 1, &state), Err(Error::UnknownKey)));
    }
}
