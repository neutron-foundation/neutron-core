//! `neutron build`: packages a particle for installation. Cores are never
//! bundled: the packaged app installs the cores it lacks from its release
//! channel on first start (see bootstrap.rs), which `--update-url` and
//! `--update-key` (or `NEUTRON_UPDATE_URL` and `NEUTRON_UPDATE_KEYS`) name.
//!
//! Formats, the first of each OS being its default:
//!
//! - `deb` (Linux): installs the particle under
//!   `/usr/lib/neutron/particles/<id>` with a desktop entry, and depends on
//!   the `neutron` package, which provides the launcher.
//! - `appimage` (Linux, `appimagetool`): one file holding a copy of the
//!   launcher as `AppRun`, which runs the particle beside it. Set
//!   `NEUTRON_APPIMAGE_RUNTIME` to a vetted AppImage runtime file.
//! - `dmg` (macOS): `<name>.app` with the particle in
//!   `Contents/Resources/particle` and a copy of the launcher as its
//!   executable; on a Mac, also signed with `--sign` and wrapped in a `.dmg`.
//! - `nsis` (Windows, `makensis`): installs `<name>.exe`, a copy of the
//!   launcher made a GUI program, and the particle beside it for the current
//!   user, with a Start menu shortcut and an uninstaller.
//! - `msix` (Windows, `makeappx` and `signtool` from the Windows SDK): the
//!   same files in an MSIX package, signed with `--sign`.
//!
//! Every format but `deb` carries a launcher: the running `neutron` unless
//! `--launcher` names one built for the target, which lets one machine
//! package for another.

use crate::bootstrap::{channel_file, CHANNEL_FILE};
use neutron_launcher::mac_bundle;
use neutron_launcher::particle::Particle;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

/// The icon of packages that need one: AppImage and MSIX.
const DEFAULT_ICON: &[u8] = include_bytes!("../assets/icon.png");

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Target {
    Linux,
    Macos,
    Windows,
}

impl Target {
    pub fn host() -> Target {
        if cfg!(target_os = "macos") {
            Target::Macos
        } else if cfg!(windows) {
            Target::Windows
        } else {
            Target::Linux
        }
    }
    pub fn parse(s: &str) -> Result<Target, String> {
        match s {
            "linux" => Ok(Target::Linux),
            "macos" => Ok(Target::Macos),
            "windows" => Ok(Target::Windows),
            _ => Err(format!("unknown target {s}; use linux, macos, or windows")),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Format {
    Deb,
    AppImage,
    Dmg,
    Nsis,
    Msix,
}

impl Format {
    /// The default format for a target.
    pub fn of(target: Target) -> Format {
        match target {
            Target::Linux => Format::Deb,
            Target::Macos => Format::Dmg,
            Target::Windows => Format::Nsis,
        }
    }
    pub fn parse(s: &str) -> Result<Format, String> {
        match s {
            "deb" => Ok(Format::Deb),
            "appimage" => Ok(Format::AppImage),
            "dmg" => Ok(Format::Dmg),
            "nsis" => Ok(Format::Nsis),
            "msix" => Ok(Format::Msix),
            _ => Err(format!("unknown format {s}; use deb, appimage, dmg, nsis, or msix")),
        }
    }
    pub fn target(self) -> Target {
        match self {
            Format::Deb | Format::AppImage => Target::Linux,
            Format::Dmg => Target::Macos,
            Format::Nsis | Format::Msix => Target::Windows,
        }
    }
}

pub struct Options {
    pub out: PathBuf,
    pub format: Format,
    /// The launcher to copy into the package; default the running neutron.
    pub launcher: Option<PathBuf>,
    /// macOS: the codesign identity. MSIX: the certificate subject, such as
    /// `CN=Example Corp`, which is also the package's publisher.
    pub sign: Option<String>,
    /// The release channel the app installs missing cores from: the base
    /// URL and trusted public keys (hex).
    pub update_url: Option<String>,
    pub update_keys: Vec<String>,
}

pub fn build(particle_dir: &Path, options: &Options) -> Result<PathBuf, String> {
    let particle = Particle::load(particle_dir)?;
    // The version goes into file names, so it may not hold a path.
    deb_version(&particle.version)?;
    if options.update_url.is_some() == options.update_keys.is_empty() {
        return Err("--update-url and --update-key go together".into());
    }
    match &options.update_url {
        Some(url) => {
            // Users' machines fetch only https; file:// is for local tests.
            let local = url.starts_with("file://") && std::env::var_os("NEUTRON_UPDATE_ALLOW_FILE").is_some_and(|v| v == "1");
            if !url.starts_with("https://") && !local {
                return Err(format!("--update-url {url}: the release channel must be https://"));
            }
            crate::update::Source::new(url.clone(), options.update_keys.iter().map(String::as_str), "--update-key")?;
            eprintln!("neutron: the app installs missing cores from {url}");
        }
        None => eprintln!("neutron: no release channel (--update-url); the app cannot install the cores it needs"),
    }
    if options.format == Format::Msix && options.sign.is_none() {
        return Err("--format msix needs --sign <certificate subject>: Windows installs only signed MSIX packages".into());
    }
    fs::create_dir_all(&options.out).map_err(|e| e.to_string())?;
    if options.format.target() != Target::host() && options.launcher.is_none() && options.format != Format::Deb {
        return Err("packaging for another OS needs --launcher <neutron executable built for it>".into());
    }
    let launcher = match &options.launcher {
        Some(l) => l.clone(),
        None => std::env::current_exe().map_err(|e| e.to_string())?,
    };
    let package = Package { particle: &particle, dir: particle_dir, options };
    match options.format {
        Format::Deb => build_deb(&package),
        Format::AppImage => build_appimage(&package, &launcher),
        Format::Dmg => {
            let app = build_app(&package, &launcher)?;
            if Target::host() != Target::Macos {
                eprintln!("neutron: signing and the .dmg need a Mac; made {} only", app.display());
                return Ok(app);
            }
            if let Some(identity) = &options.sign {
                let mut codesign = Command::new("codesign");
                codesign.args(["--force", "--options", "runtime", "--sign", identity]);
                // Notarization needs a secure timestamp; an ad-hoc signature ("-") cannot have one.
                if identity != "-" {
                    codesign.arg("--timestamp");
                }
                run(codesign.arg(&app))?;
            }
            build_dmg(&particle, &app, &options.out)
        }
        Format::Nsis => build_windows(&package, &launcher),
        Format::Msix => build_msix(&package, &launcher),
    }
}

/// What is being packaged.
struct Package<'a> {
    particle: &'a Particle,
    dir: &'a Path,
    options: &'a Options,
}

impl Package<'_> {
    /// Copies the particle to `to`, with its release channel.
    fn copy_to(&self, to: &Path) -> Result<(), String> {
        copy_particle(self.dir, to)?;
        if let Some(url) = &self.options.update_url {
            fs::write(to.join(CHANNEL_FILE), channel_file(url, &self.options.update_keys, "stable")).map_err(|e| e.to_string())?;
        }
        Ok(())
    }
}

fn run(cmd: &mut Command) -> Result<(), String> {
    let name = cmd.get_program().to_string_lossy().into_owned();
    let status = cmd.status().map_err(|e| format!("{name}: {e}"))?;
    if status.success() { Ok(()) } else { Err(format!("{name} failed")) }
}

fn fresh_dir(dir: &Path) -> Result<(), String> {
    if dir.exists() {
        fs::remove_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))
}

// ---- macOS ------------------------------------------------------------------

/// `<out>/<name>.app`. It has no Dock tile of its own (LSUIElement): the
/// launcher starts the host from the particle's runtime bundle, which has.
fn build_app(package: &Package, launcher: &Path) -> Result<PathBuf, String> {
    let (particle, out) = (package.particle, &package.options.out);
    let name = mac_bundle::bundle_name(particle);
    let app = out.join(format!("{name}.app"));
    fresh_dir(&app)?;
    let contents = app.join("Contents");
    let exe = contents.join("MacOS").join(&name);
    fs::create_dir_all(exe.parent().unwrap()).map_err(|e| e.to_string())?;
    fs::copy(launcher, &exe).map_err(|e| format!("{}: {e}", launcher.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&exe, fs::Permissions::from_mode(0o755)).map_err(|e| e.to_string())?;
    }
    package.copy_to(&contents.join("Resources").join("particle"))?;
    fs::write(contents.join("Info.plist"), mac_bundle::info_plist(particle, &name, true)).map_err(|e| e.to_string())?;
    fs::write(contents.join("PkgInfo"), b"APPL????").map_err(|e| e.to_string())?;
    Ok(app)
}

/// A compressed disk image with the app and a link to /Applications, to drag
/// it onto.
fn build_dmg(particle: &Particle, app: &Path, out: &Path) -> Result<PathBuf, String> {
    let name = mac_bundle::bundle_name(particle);
    let stage = out.join(format!(".{name}.dmg-stage"));
    fresh_dir(&stage)?;
    run(Command::new("ditto").arg(app).arg(stage.join(app.file_name().unwrap())))?;
    #[cfg(unix)]
    std::os::unix::fs::symlink("/Applications", stage.join("Applications")).map_err(|e| e.to_string())?;
    let dmg = out.join(format!("{name}-{}.dmg", particle.version));
    let made = run(Command::new("hdiutil").args(["create", "-quiet", "-ov", "-format", "UDZO", "-volname", &name, "-srcfolder"]).arg(&stage).arg(&dmg));
    fs::remove_dir_all(&stage).ok();
    made.map(|()| dmg)
}

// ---- Windows ----------------------------------------------------------------

/// A file name Windows accepts, from the particle's name, or its ID.
fn windows_name(particle: &Particle) -> String {
    let name: String = particle.name.chars().map(|c| if "<>:\"/\\|?*".contains(c) || c.is_control() { '-' } else { c }).collect();
    let name = name.trim().trim_end_matches('.');
    if name.is_empty() { particle.id.clone() } else { name.to_owned() }
}

/// The NSIS form of a string inside double quotes.
fn nsis(s: &str) -> String {
    s.replace('$', "$$").replace('"', "$\\\"").replace(['\r', '\n'], " ")
}

/// Marks a Windows executable as a GUI program, as `editbin /subsystem:windows`
/// does, so starting it opens no console window. Returns its machine type
/// (such as 0x8664 for x64), or None if it is not a PE.
fn make_gui_program(exe: &mut [u8]) -> Option<u16> {
    let (pe, at) = subsystem_offset(exe)?;
    exe[at..at + 2].copy_from_slice(&2u16.to_le_bytes()); // IMAGE_SUBSYSTEM_WINDOWS_GUI
    Some(u16::from_le_bytes([exe[pe + 4], exe[pe + 5]]))
}

/// Where a Windows executable's PE header and its subsystem field are, or
/// None if it is not a PE.
pub(crate) fn subsystem_offset(exe: &[u8]) -> Option<(usize, usize)> {
    let pe = u32::from_le_bytes(exe.get(0x3c..0x40)?.try_into().unwrap()) as usize;
    // The subsystem is 68 bytes into the optional header, which follows the
    // 4-byte signature and the 20-byte file header, in PE32 and PE32+ alike.
    let at = pe + 4 + 20 + 68;
    if exe.len() < at + 2 || &exe[..2] != b"MZ" || exe.get(pe..pe + 4) != Some(b"PE\0\0") {
        return None;
    }
    Some((pe, at))
}

/// Whether a Windows executable is a console program, which opens a console
/// window when started outside one.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn is_console_program(exe: &[u8]) -> bool {
    subsystem_offset(exe).is_some_and(|(_, at)| u16::from_le_bytes([exe[at], exe[at + 1]]) == 3) // IMAGE_SUBSYSTEM_WINDOWS_CUI
}

/// Stages `<name>.exe`, a GUI-program copy of the launcher, and the particle
/// beside it in a fresh `stage`. Returns the launcher's machine type.
fn stage_windows_app(package: &Package, launcher: &Path, name: &str, stage: &Path) -> Result<u16, String> {
    fresh_dir(stage)?;
    let mut exe = fs::read(launcher).map_err(|e| format!("{}: {e}", launcher.display()))?;
    let Some(machine) = make_gui_program(&mut exe) else {
        return Err(format!("{} is not a Windows executable", launcher.display()));
    };
    fs::write(stage.join(format!("{name}.exe")), exe).map_err(|e| e.to_string())?;
    package.copy_to(&stage.join("particle"))?;
    Ok(machine)
}

fn build_windows(package: &Package, launcher: &Path) -> Result<PathBuf, String> {
    let (particle, out) = (package.particle, &package.options.out);
    let name = windows_name(particle);
    let stage = out.join(format!(".{name}.windows-stage"));
    stage_windows_app(package, launcher, &name, &stage)?;
    let setup = out.join(format!("{name}-{}-setup.exe", particle.version));
    let script = stage.join("installer.nsi");
    fs::write(&script, nsis_script(particle, &name, &stage, &setup)).map_err(|e| e.to_string())?;
    let made = run(Command::new("makensis").args(["-V2", "-INPUTCHARSET", "UTF8"]).arg(&script))
        .map_err(|e| format!("{e} (the Windows installer needs NSIS: https://nsis.sourceforge.io)"));
    fs::remove_dir_all(&stage).ok();
    made.map(|()| setup)
}

/// A per-user installer, which needs no administrator rights: the app in
/// %LOCALAPPDATA%\Programs\<name>, a Start menu shortcut, and an entry in
/// Apps & features that runs the uninstaller.
fn nsis_script(particle: &Particle, name: &str, stage: &Path, setup: &Path) -> String {
    let path = |p: &Path| nsis(&std::path::absolute(p).unwrap_or(p.to_path_buf()).to_string_lossy());
    let key = format!("Software\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\{}", nsis(&particle.id));
    format!(
        r#"Unicode true
RequestExecutionLevel user
Name "{display}"
OutFile "{setup}"
InstallDir "$LOCALAPPDATA\Programs\{name}"
SetCompressor /SOLID lzma
Page directory
Page instfiles
UninstPage uninstConfirm
UninstPage instfiles

Section
  SetOutPath "$INSTDIR"
  File "{stage}\{name}.exe"
  File /r "{stage}\particle"
  WriteUninstaller "$INSTDIR\Uninstall.exe"
  CreateShortcut "$SMPROGRAMS\{name}.lnk" "$INSTDIR\{name}.exe"
  WriteRegStr HKCU "{key}" "DisplayName" "{display}"
  WriteRegStr HKCU "{key}" "DisplayVersion" "{version}"
  WriteRegStr HKCU "{key}" "DisplayIcon" "$INSTDIR\{name}.exe"
  WriteRegStr HKCU "{key}" "InstallLocation" "$INSTDIR"
  WriteRegStr HKCU "{key}" "UninstallString" '"$INSTDIR\Uninstall.exe"'
  WriteRegDWORD HKCU "{key}" "NoModify" 1
  WriteRegDWORD HKCU "{key}" "NoRepair" 1
SectionEnd

Section "Uninstall"
  Delete "$SMPROGRAMS\{name}.lnk"
  RMDir /r "$INSTDIR\particle"
  Delete "$INSTDIR\{name}.exe"
  Delete "$INSTDIR\Uninstall.exe"
  RMDir "$INSTDIR"
  DeleteRegKey HKCU "{key}"
SectionEnd
"#,
        display = nsis(&particle.name),
        name = nsis(name),
        version = nsis(&particle.version),
        setup = path(setup),
        stage = path(stage),
    )
}

/// An MSIX package of the same files as the NSIS installer. Windows installs
/// it per user; it must be signed by a certificate the machine trusts, whose
/// subject is the package's publisher (`--sign`).
fn build_msix(package: &Package, launcher: &Path) -> Result<PathBuf, String> {
    let (particle, out) = (package.particle, &package.options.out);
    let name = windows_name(particle);
    let stage = out.join(format!(".{name}.msix-stage"));
    let made = (|| {
        let arch = match stage_windows_app(package, launcher, &name, &stage)? {
            0x8664 => "x64",
            0xaa64 => "arm64",
            other => return Err(format!("{}: unsupported machine type {other:#x}", launcher.display())),
        };
        let assets = stage.join("Assets");
        fs::create_dir_all(&assets).map_err(|e| e.to_string())?;
        for logo in ["StoreLogo", "Square150x150Logo", "Square44x44Logo"] {
            fs::write(assets.join(format!("{logo}.png")), DEFAULT_ICON).map_err(|e| e.to_string())?;
        }
        let publisher = match package.options.sign.as_deref().unwrap_or_default() {
            s if s.starts_with("CN=") => s.to_owned(),
            // A distinguished name quotes values with special characters.
            s if s.contains([',', '+', '=', '"', '<', '>', '#', ';']) => format!("CN=\"{}\"", s.replace('"', "\"\"")),
            s => format!("CN={s}"),
        };
        fs::write(stage.join("AppxManifest.xml"), appx_manifest(particle, &name, &publisher, arch)?).map_err(|e| e.to_string())?;
        let msix = out.join(format!("{name}-{}.msix", particle.version));
        run(Command::new(sdk_tool("makeappx")).args(["pack", "/o", "/d"]).arg(&stage).arg("/p").arg(&msix))
            .map_err(|e| format!("{e} (MSIX packages need the Windows SDK's makeappx)"))?;
        // The timestamp keeps the package installable after the
        // certificate expires.
        let timestamp = std::env::var("NEUTRON_TIMESTAMP_URL").unwrap_or("http://timestamp.digicert.com".into());
        let mut sign = Command::new(sdk_tool("signtool"));
        sign.args(["sign", "/fd", "SHA256", "/n", &common_name(&publisher)]);
        if !timestamp.is_empty() {
            sign.args(["/tr", &timestamp, "/td", "SHA256"]);
        }
        run(sign.arg(&msix))?;
        Ok(msix)
    })();
    fs::remove_dir_all(&stage).ok();
    made
}

/// The CN of a certificate subject such as `CN=Example Corp, O=Example` or
/// `CN="Example, Inc."`.
fn common_name(subject: &str) -> String {
    let Some(rest) = subject.split_once("CN=").map(|(_, r)| r) else { return subject.to_owned() };
    if let Some(quoted) = rest.strip_prefix('"') {
        let mut out = String::new();
        let mut chars = quoted.chars().peekable();
        while let Some(c) = chars.next() {
            if c == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                } else {
                    break;
                }
            }
            out.push(c);
        }
        return out;
    }
    rest.split(',').next().unwrap_or(rest).trim().to_owned()
}

/// MSIX versions are four numbers up to 65535.
fn msix_version(v: &str) -> Result<String, String> {
    let parts: Vec<&str> = v.split('.').collect();
    let ok = (1..=4).contains(&parts.len()) && parts.iter().all(|p| p.parse::<u16>().is_ok());
    if !ok {
        return Err(format!("version {v:?} is not an MSIX version (up to four numbers, each at most 65535)"));
    }
    let mut parts: Vec<String> = parts.iter().map(|p| p.parse::<u16>().unwrap().to_string()).collect();
    parts.resize(4, "0".into());
    Ok(parts.join("."))
}

fn xml(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;").replace(['\r', '\n'], " ")
}

/// A full trust desktop app. File system and registry write virtualization
/// are off, so cores the app installs go to the shared per-user core store
/// rather than a copy private to this package.
fn appx_manifest(particle: &Particle, name: &str, publisher: &str, arch: &str) -> Result<String, String> {
    // Identity names are 3 to 50 letters, digits, dots, and dashes; refuse
    // rather than change an ID, so two particles never share one.
    let identity = &particle.id;
    let lower = identity.to_ascii_lowercase();
    let ok = (3..=50).contains(&identity.len())
        && identity.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-')
        && !identity.ends_with('.')
        && !lower.starts_with("xn--")
        && !lower.contains(".xn--");
    if !ok {
        return Err(format!("particle ID {identity:?} cannot be an MSIX identity name (3 to 50 letters, digits, dots, and dashes, not ending in a dot, without xn--)"));
    }
    Ok(format!(
        r#"<?xml version="1.0" encoding="utf-8"?>
<Package xmlns="http://schemas.microsoft.com/appx/manifest/foundation/windows10"
  xmlns:uap="http://schemas.microsoft.com/appx/manifest/uap/windows10"
  xmlns:rescap="http://schemas.microsoft.com/appx/manifest/foundation/windows10/restrictedcapabilities"
  xmlns:uap3="http://schemas.microsoft.com/appx/manifest/uap/windows10/3"
  xmlns:desktop="http://schemas.microsoft.com/appx/manifest/desktop/windows10"
  xmlns:desktop6="http://schemas.microsoft.com/appx/manifest/desktop/windows10/6"
  IgnorableNamespaces="uap rescap uap3 desktop desktop6">
  <Identity Name="{identity}" Publisher="{publisher}" Version="{version}" ProcessorArchitecture="{arch}" />
  <Properties>
    <DisplayName>{display}</DisplayName>
    <PublisherDisplayName>{publisher_name}</PublisherDisplayName>
    <Logo>Assets\StoreLogo.png</Logo>
    <desktop6:FileSystemWriteVirtualization>disabled</desktop6:FileSystemWriteVirtualization>
    <desktop6:RegistryWriteVirtualization>disabled</desktop6:RegistryWriteVirtualization>
  </Properties>
  <Dependencies>
    <TargetDeviceFamily Name="Windows.Desktop" MinVersion="10.0.19041.0" MaxVersionTested="10.0.26100.0" />
  </Dependencies>
  <Resources>
    <Resource Language="en-us" />
  </Resources>
  <Applications>
    <Application Id="App" Executable="{exe}" EntryPoint="Windows.FullTrustApplication">
      <uap:VisualElements DisplayName="{display}" Description="{display}" BackgroundColor="transparent"
        Square150x150Logo="Assets\Square150x150Logo.png" Square44x44Logo="Assets\Square44x44Logo.png" />
      <Extensions>
        <!-- A path that survives app updates, unlike the install directory,
             which is named after the version: the update schedule runs it. -->
        <uap3:Extension Category="windows.appExecutionAlias" Executable="{exe}" EntryPoint="Windows.FullTrustApplication">
          <uap3:AppExecutionAlias>
            <desktop:ExecutionAlias Alias="{identity}.exe" />
          </uap3:AppExecutionAlias>
        </uap3:Extension>
      </Extensions>
    </Application>
  </Applications>
  <Capabilities>
    <rescap:Capability Name="runFullTrust" />
    <rescap:Capability Name="unvirtualizedResources" />
  </Capabilities>
</Package>
"#,
        identity = xml(identity),
        publisher = xml(publisher),
        version = msix_version(&particle.version)?,
        display = xml(&particle.name),
        publisher_name = xml(&common_name(publisher)),
        exe = xml(&format!("{name}.exe")),
    ))
}

/// A Windows SDK tool: from PATH, else from the newest installed SDK.
fn sdk_tool(name: &str) -> PathBuf {
    let exe = format!("{name}.exe");
    let on_path = std::env::var_os("PATH").is_some_and(|p| std::env::split_paths(&p).any(|d| d.join(&exe).is_file() || d.join(name).is_file()));
    if !on_path {
        let kits = std::env::var_os("ProgramFiles(x86)").map(|p| PathBuf::from(p).join("Windows Kits").join("10").join("bin"));
        let arch = if cfg!(target_arch = "aarch64") { "arm64" } else { "x64" };
        let newest = kits
            .and_then(|k| fs::read_dir(k).ok())
            .into_iter()
            .flatten()
            .filter_map(|e| e.ok())
            .map(|e| e.path().join(arch).join(&exe))
            .filter(|p| p.is_file())
            .max_by_key(|p| {
                let version = p.parent().and_then(Path::parent).and_then(Path::file_name).map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                version.split('.').map(|n| n.parse::<u32>().unwrap_or(0)).collect::<Vec<_>>()
            });
        if let Some(path) = newest {
            return path;
        }
    }
    PathBuf::from(name)
}

// ---- Linux ------------------------------------------------------------------

fn build_deb(package: &Package) -> Result<PathBuf, String> {
    let (particle, out) = (package.particle, &package.options.out);
    let version = deb_version(&particle.version)?;
    let deb_name = particle.id.to_ascii_lowercase().replace('_', "-");
    let arch = match std::env::consts::ARCH {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        other => other,
    };
    let stage = out.join(format!(".{deb_name}.stage"));
    if stage.exists() {
        fs::remove_dir_all(&stage).map_err(|e| e.to_string())?;
    }
    let install_dir = format!("/usr/lib/neutron/particles/{}", particle.id);
    let dest = stage.join(install_dir.trim_start_matches('/'));
    package.copy_to(&dest)?;

    let apps = stage.join("usr/share/applications");
    fs::create_dir_all(&apps).map_err(|e| e.to_string())?;
    fs::write(
        apps.join(format!("{}.desktop", particle.id)),
        format!(
            "[Desktop Entry]\nType=Application\nName={name}\nExec=neutron run {dir} --install-cores\nStartupWMClass={id}\nTerminal=false\n",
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
            "Package: {deb_name}\nVersion: {version}\nArchitecture: {arch}\nMaintainer: Neutron particle packager <noreply@neutron.dev>\nDepends: neutron (>= 0.1)\nDescription: {name}\n A Neutron particle ({id}).\n",
            name = particle.name.replace('\n', " "),
            id = particle.id,
        ),
    )
    .map_err(|e| e.to_string())?;

    let deb = out.join(format!("{deb_name}_{version}_{arch}.deb"));
    let made = run(Command::new("dpkg-deb").args(["--root-owner-group", "--build"]).arg(&stage).arg(&deb));
    fs::remove_dir_all(&stage).ok();
    made.map(|()| deb)
}

/// The AppImage architecture name of an ELF executable.
fn elf_arch(exe: &[u8]) -> Option<&'static str> {
    if exe.get(..4) != Some(b"\x7fELF".as_slice()) {
        return None;
    }
    match u16::from_le_bytes([*exe.get(18)?, *exe.get(19)?]) {
        0x3e => Some("x86_64"),
        0xb7 => Some("aarch64"),
        _ => None,
    }
}

/// One self-contained file: the launcher as AppRun, which runs the particle
/// beside it, with a desktop entry and icon.
fn build_appimage(package: &Package, launcher: &Path) -> Result<PathBuf, String> {
    let (particle, out) = (package.particle, &package.options.out);
    let appdir = out.join(format!(".{}.AppDir", particle.id));
    let made = (|| {
        fresh_dir(&appdir)?;
        let exe = fs::read(launcher).map_err(|e| format!("{}: {e}", launcher.display()))?;
        let arch = elf_arch(&exe).ok_or_else(|| format!("{} is not a Linux executable", launcher.display()))?;
        let app_run = appdir.join("AppRun");
        fs::write(&app_run, exe).map_err(|e| e.to_string())?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&app_run, fs::Permissions::from_mode(0o755)).map_err(|e| e.to_string())?;
        }
        package.copy_to(&appdir.join("particle"))?;
        fs::write(appdir.join(format!("{}.png", particle.id)), DEFAULT_ICON).map_err(|e| e.to_string())?;
        fs::write(
            appdir.join(format!("{}.desktop", particle.id)),
            format!(
                "[Desktop Entry]\nType=Application\nName={name}\nExec=AppRun\nIcon={id}\nCategories=Utility;\nStartupWMClass={id}\nTerminal=false\n",
                name = desktop_escape(&particle.name),
                id = particle.id,
            ),
        )
        .map_err(|e| e.to_string())?;
        let file_name: String = windows_name(particle).chars().map(|c| if c.is_whitespace() { '_' } else { c }).collect();
        let image = out.join(format!("{file_name}-{}-{arch}.AppImage", particle.version));
        // The runtime is the first code that runs on users' machines; pin it
        // with NEUTRON_APPIMAGE_RUNTIME, or appimagetool downloads its latest.
        let mut tool = Command::new("appimagetool");
        tool.arg("--no-appstream");
        if let Some(runtime) = std::env::var_os("NEUTRON_APPIMAGE_RUNTIME") {
            tool.arg("--runtime-file").arg(runtime);
        }
        run(tool.arg(&appdir).arg(&image).env("ARCH", arch))
            .map_err(|e| format!("{e} (AppImages need appimagetool: https://github.com/AppImage/appimagetool)"))?;
        Ok(image)
    })();
    fs::remove_dir_all(&appdir).ok();
    made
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
