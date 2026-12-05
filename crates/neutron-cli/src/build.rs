//! `neutron build`: packages a particle for installation.
//!
//! Linux: a `.deb` that installs the particle under
//! `/usr/lib/neutron/particles/<id>` with a desktop entry, and depends on the
//! `neutron` package, so installing the app installs Neutron if it is
//! missing. Cores are not bundled; they come from the core store.

use neutron_launcher::particle::Particle;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

pub fn build(particle_dir: &Path, out: &Path) -> Result<PathBuf, String> {
    let particle = Particle::load(particle_dir)?;
    if !cfg!(target_os = "linux") {
        return Err("neutron build currently produces Linux .deb packages only".into());
    }
    fs::create_dir_all(out).map_err(|e| e.to_string())?;
    let version = deb_version(&particle.version)?;
    let package = particle.id.to_ascii_lowercase().replace('_', "-");
    let arch = match std::env::consts::ARCH {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        other => other,
    };
    let stage = out.join(format!(".{package}.stage"));
    if stage.exists() {
        fs::remove_dir_all(&stage).map_err(|e| e.to_string())?;
    }
    let install_dir = format!("/usr/lib/neutron/particles/{}", particle.id);
    let dest = stage.join(install_dir.trim_start_matches('/'));
    copy_particle(particle_dir, &dest)?;

    let apps = stage.join("usr/share/applications");
    fs::create_dir_all(&apps).map_err(|e| e.to_string())?;
    fs::write(
        apps.join(format!("{}.desktop", particle.id)),
        format!(
            "[Desktop Entry]\nType=Application\nName={name}\nExec=neutron run {dir}\nStartupWMClass={id}\nTerminal=false\n",
            name = desktop_escape(&particle.name),
            dir = install_dir,
            id = particle.id,
        ),
    )
    .map_err(|e| e.to_string())?;

    let debian = stage.join("DEBIAN");
    fs::create_dir_all(&debian).map_err(|e| e.to_string())?;
    fs::write(
        debian.join("control"),
        format!(
            "Package: {package}\nVersion: {version}\nArchitecture: {arch}\nMaintainer: Neutron particle packager <noreply@neutron.dev>\nDepends: neutron (>= 0.1)\nDescription: {name}\n A Neutron particle ({id}).\n",
            name = particle.name.replace('\n', " "),
            id = particle.id,
        ),
    )
    .map_err(|e| e.to_string())?;

    let deb = out.join(format!("{package}_{version}_{arch}.deb"));
    let status = Command::new("dpkg-deb")
        .args(["--root-owner-group", "--build"])
        .arg(&stage)
        .arg(&deb)
        .status()
        .map_err(|e| format!("dpkg-deb: {e}"))?;
    fs::remove_dir_all(&stage).ok();
    if !status.success() {
        return Err("dpkg-deb failed".into());
    }
    Ok(deb)
}

/// Debian versions must start with a digit and avoid most punctuation.
fn deb_version(v: &str) -> Result<String, String> {
    let ok = v.starts_with(|c: char| c.is_ascii_digit()) && v.chars().all(|c| c.is_ascii_alphanumeric() || ".+~-".contains(c));
    if ok { Ok(v.to_owned()) } else { Err(format!("version {v:?} is not a valid package version")) }
}

/// Desktop entry values may not contain newlines.
fn desktop_escape(s: &str) -> String {
    s.replace(['\n', '\r'], " ")
}

/// Copies the particle without symlinks, so a package never points outside
/// itself.
fn copy_particle(from: &Path, to: &Path) -> Result<(), String> {
    fs::create_dir_all(to).map_err(|e| e.to_string())?;
    for entry in fs::read_dir(from).map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        let kind = entry.file_type().map_err(|e| e.to_string())?;
        let name = entry.file_name();
        if name.to_string_lossy().starts_with('.') {
            continue;
        }
        let dest = to.join(&name);
        if kind.is_dir() {
            copy_particle(&entry.path(), &dest)?;
        } else if kind.is_file() {
            fs::copy(entry.path(), &dest).map_err(|e| e.to_string())?;
        } else {
            return Err(format!("{} is a symlink or special file; packages may not contain them", entry.path().display()));
        }
    }
    Ok(())
}
