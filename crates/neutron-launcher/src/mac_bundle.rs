//! The particle's own app bundle on macOS. AppKit and LaunchServices take an
//! app's name, menu bar title, Dock and Cmd-Tab entry, and bundle ID (which
//! camera and microphone permissions belong to) from the bundle its
//! executable is in. A core host run from the core has the core's identity,
//! so for a core whose host is one self-contained file (`bundleHost` in
//! core.json) the launcher keeps a bundle per particle,
//! `<data>/particles/<id>/app/<name>.app`, with a copy of the host and the
//! particle's Info.plist, and starts the host from there.

use crate::particle::{data_dir, Particle};
use std::fs;
use std::path::{Path, PathBuf};

/// Creates or refreshes the particle's bundle and returns the host
/// executable inside it. Files are rewritten only when they differ, each
/// through a temporary file and a rename, so a running copy is never
/// modified in place.
pub fn prepare(particle: &Particle, host: &Path) -> Result<PathBuf, String> {
    prepare_in(&data_dir().join("particles").join(&particle.id).join("app"), particle, host)
}

fn prepare_in(apps: &Path, particle: &Particle, host: &Path) -> Result<PathBuf, String> {
    let err = |p: &Path, e: std::io::Error| format!("{}: {e}", p.display());
    let name = bundle_name(particle);
    let bundle = apps.join(format!("{name}.app"));
    let exe_name = host.file_name().ok_or_else(|| format!("{}: not a file", host.display()))?;
    let macos = bundle.join("Contents").join("MacOS");
    fs::create_dir_all(&macos).map_err(|e| err(&macos, e))?;
    // A renamed particle leaves its old bundle behind.
    for entry in fs::read_dir(apps).map_err(|e| err(apps, e))?.flatten() {
        if entry.path() != bundle && entry.path().extension().is_some_and(|x| x == "app") {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
    let host_bytes = fs::read(host).map_err(|e| err(host, e))?;
    let exe = macos.join(exe_name);
    write_if_changed(&exe, &host_bytes, true)?;
    let contents = bundle.join("Contents");
    write_if_changed(&contents.join("Info.plist"), info_plist(particle, &exe_name.to_string_lossy(), false).as_bytes(), false)?;
    write_if_changed(&contents.join("PkgInfo"), b"APPL????", false)?;
    Ok(exe)
}

fn write_if_changed(path: &Path, bytes: &[u8], executable: bool) -> Result<(), String> {
    if fs::read(path).is_ok_and(|old| old == bytes) {
        return Ok(());
    }
    let err = |e: std::io::Error| format!("{}: {e}", path.display());
    let tmp = path.with_extension(format!("tmp{}", std::process::id()));
    fs::write(&tmp, bytes).map_err(err)?;
    #[cfg(unix)]
    if executable {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&tmp, fs::Permissions::from_mode(0o755)).map_err(err)?;
    }
    #[cfg(not(unix))]
    let _ = executable;
    fs::rename(&tmp, path).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        err(e)
    })
}

/// The bundle's file name: the particle's name without characters that a
/// file name or Finder cannot show, or its ID when nothing is left.
pub fn bundle_name(particle: &Particle) -> String {
    let name: String = particle.name.chars().map(|c| if c == '/' || c == ':' || c.is_control() { '-' } else { c }).collect();
    let name = name.trim().trim_start_matches('.');
    if name.is_empty() { particle.id.clone() } else { name.to_owned() }
}

fn xml(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

/// The Info.plist of a particle's bundle. A `ui_element` bundle gets no Dock
/// tile or menu bar of its own: `neutron build`'s .app, whose launcher starts
/// the host from the runtime bundle above, which has them.
pub fn info_plist(particle: &Particle, exe: &str, ui_element: bool) -> String {
    let entries = [
        ("CFBundleExecutable", xml(exe)),
        ("CFBundleIdentifier", xml(&particle.id)),
        ("CFBundleName", xml(&particle.name)),
        ("CFBundleDisplayName", xml(&particle.name)),
        ("CFBundlePackageType", "APPL".to_owned()),
        ("CFBundleShortVersionString", xml(&particle.version)),
        ("CFBundleVersion", xml(&particle.version)),
        ("CFBundleInfoDictionaryVersion", "6.0".to_owned()),
    ];
    let mut out = String::from(concat!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n",
        "<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n",
        "<plist version=\"1.0\">\n<dict>\n",
    ));
    for (key, value) in entries {
        out += &format!("\t<key>{key}</key>\n\t<string>{value}</string>\n");
    }
    out += "\t<key>NSHighResolutionCapable</key>\n\t<true/>\n";
    if ui_element {
        out += "\t<key>LSUIElement</key>\n\t<true/>\n";
    }
    out += "</dict>\n</plist>\n";
    out
}

// Unix only: the names it tries are fine on macOS but not on Windows.
#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn keeps_one_bundle_per_particle_named_after_it() {
        let dir = std::env::temp_dir().join(format!("neutron-bundle-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let host = dir.join("neutron-wkwebview-host");
        fs::write(&host, b"host v1").unwrap();
        let text = r#"{ "id": "com.example.chat", "name": "Chat & <Co>", "version": "1.2.0", "engine": { "system": "*" } }"#;
        let particle = Particle::parse(&dir, text).unwrap();
        let apps = dir.join("apps");

        let exe = prepare_in(&apps, &particle, &host).unwrap();
        assert_eq!(exe, apps.join("Chat & <Co>.app/Contents/MacOS/neutron-wkwebview-host"));
        assert_eq!(fs::read(&exe).unwrap(), b"host v1");
        let plist = fs::read_to_string(apps.join("Chat & <Co>.app/Contents/Info.plist")).unwrap();
        assert!(plist.contains("<key>CFBundleName</key>\n\t<string>Chat &amp; &lt;Co&gt;</string>"), "{plist}");
        assert!(plist.contains("<string>com.example.chat</string>"));
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(fs::metadata(&exe).unwrap().permissions().mode() & 0o777, 0o755);

        // A new core version replaces the copy; a rename replaces the bundle.
        fs::write(&host, b"host v2").unwrap();
        let renamed = Particle { name: "Chat: Pro/2".into(), ..particle };
        let exe = prepare_in(&apps, &renamed, &host).unwrap();
        assert_eq!(exe, apps.join("Chat- Pro-2.app/Contents/MacOS/neutron-wkwebview-host"));
        assert_eq!(fs::read(&exe).unwrap(), b"host v2");
        let left: Vec<_> = fs::read_dir(&apps).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(left, vec![std::ffi::OsString::from("Chat- Pro-2.app")]);
        fs::remove_dir_all(&dir).unwrap();
    }
}
