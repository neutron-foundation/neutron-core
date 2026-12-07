//! `neutron`: run particles and manage cores.
//!
//!   neutron --version
//!   neutron run <particle dir> [--install-cores] [--debug-port N] [-- host switches...]
//!   neutron cores list
//!   neutron cores install <prepared core dir> [--root DIR]
//!   neutron cores remove <engine>-<version>
//!   neutron resolve <particle dir>
//!   neutron build <particle dir> [--out DIR] [--target linux|macos|windows] [--format FORMAT]
//!                 [--launcher EXE] [--sign IDENTITY] [--update-url URL --update-key HEX...]
//!
//! Run with no arguments from an app `neutron build` made, it runs the
//! particle packaged beside it, and shows errors as notifications, as such
//! an app has no terminal.
//!
//! `neutron run` first installs missing cores from the release channel in
//! NEUTRON_UPDATE_URL, or with `--install-cores` (which packaged apps use)
//! from the particle's own channel file (see bootstrap.rs).
//!   neutron update [--channel NAME] [--root DIR] [--dry-run] [--scheduled]
//!   neutron schedule install [--exe PATH] [--channel NAME] [--root DIR] | remove | status

mod bootstrap;
mod build;
mod schedule;
mod selfupdate;
mod update;

use neutron_launcher::{particle::Particle, resolve_core, resolve_runtime, run, Options};
use neutron_manager::Store;
use std::path::PathBuf;
use std::process::ExitCode;

fn main() -> ExitCode {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    // macOS gives apps opened from Finder on old systems a -psn_ argument.
    args.retain(|a| !a.starts_with("-psn_"));
    let mut bundled = None;
    if args.is_empty() {
        if let Some(dir) = bundled_particle() {
            args = vec!["run".into(), dir.to_string_lossy().into_owned(), "--install-cores".into()];
            // Errors go to a notification, named after the particle, or the
            // executable when its particle.json does not load.
            bundled = Some(match Particle::load(&dir) {
                Ok(p) => (p.name, p.id),
                Err(_) => {
                    let exe = std::env::current_exe().ok().and_then(|e| e.file_stem().map(|s| s.to_string_lossy().into_owned())).unwrap_or("neutron".into());
                    (exe.clone(), exe)
                }
            });
        }
    }
    match dispatch(&args) {
        Ok(code) => ExitCode::from(code.clamp(0, 255) as u8),
        Err(e) => {
            eprintln!("neutron: {e}");
            if let Some((name, id)) = bundled {
                neutron_launcher::notify_user(&name, &id, &format!("{name} could not start"), &e);
            }
            ExitCode::from(1)
        }
    }
}

/// Starts this app again with the same arguments, to run an update. An
/// AppImage or MSIX app starts through its AppImage file or alias, since
/// its mount or versioned directory may not outlast this process.
fn restart() {
    let exe = match schedule::this_exe() {
        Ok(e) => e,
        Err(e) => return eprintln!("neutron: not restarting: {e}"),
    };
    let args: Vec<String> = std::env::args().skip(1).filter(|a| !a.starts_with("-psn_")).collect();
    match std::process::Command::new(&exe).args(&args).spawn() {
        Ok(_) => eprintln!("neutron: restarting to run an update"),
        Err(e) => eprintln!("neutron: not restarting: {}: {e}", exe.display()),
    }
}

/// The particle of an app `neutron build` made: beside the executable on
/// Windows, in Contents/Resources on macOS.
fn bundled_particle() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let dir = exe.parent()?;
    [dir.join("particle"), dir.parent()?.join("Resources").join("particle")]
        .into_iter()
        .find(|p| p.join("particle.json").is_file())
}

fn dispatch(args: &[String]) -> Result<i32, String> {
    let store = Store::open_default();
    let words: Vec<&str> = args.iter().map(String::as_str).collect();
    match words.as_slice() {
        ["--version" | "version"] => {
            println!("neutron {}", env!("CARGO_PKG_VERSION"));
            Ok(0)
        }
        ["run", dir, rest @ ..] => {
            let particle = Particle::load(&PathBuf::from(dir))?;
            let mut options = Options::default();
            let mut install_cores = false;
            let mut it = rest.iter();
            while let Some(a) = it.next() {
                match *a {
                    "--install-cores" => install_cores = true,
                    "--debug-port" => options.debug_port = Some(it.next().ok_or("--debug-port needs a value")?.parse().map_err(|_| "bad port")?),
                    "--" => options.host_args.extend(it.by_ref().map(|s| s.to_string())),
                    other => return Err(format!("unknown option {other}")),
                }
            }
            let cores = |p: &Particle| -> Result<_, String> {
                bootstrap::install_missing(p, &store, install_cores)?;
                Ok((resolve_core(p, &store)?, resolve_runtime(p, &store)?))
            };
            // A packaged app runs the newest update its channel installed,
            // or the package itself when that update cannot start (such as
            // offline, when it needs a core that is not installed).
            let packaged = particle.clone();
            let (particle, _particle_lease, (core, runtime)) = match install_cores.then(|| selfupdate::choose(&particle)).flatten() {
                Some((update, lease)) => match cores(&update) {
                    Ok(c) => (update, Some(lease), c),
                    Err(e) => {
                        eprintln!("neutron: not running {} {}: {e}; running the packaged {}", update.name, update.version, particle.version);
                        drop(lease);
                        let c = cores(&particle)?;
                        (particle, None, c)
                    }
                },
                None => {
                    let c = cores(&particle)?;
                    (particle, None, c)
                }
            };
            if install_cores {
                // A packaged app keeps the cores and particles apps installed patched.
                schedule::ensure(&store);
            }
            if std::env::var_os("NEUTRON_NO_SANDBOX").is_some() {
                options.host_args.push("--no-sandbox".into());
            }
            // Garbage collection keeps cores particles used recently. A
            // failure to record it must not stop the particle from starting.
            let data = neutron_launcher::particle::data_dir();
            for c in [Some(&core), runtime.as_ref()].into_iter().flatten() {
                if let Err(e) = neutron_update::record_use(&data, &particle.id, &c.info, neutron_update::unix_now()) {
                    eprintln!("neutron: recording core use: {e}");
                }
            }
            if install_cores {
                // An update installed while it runs is offered to the
                // particle, or the user (selfupdate.rs, newer).
                if let Ok(running) = semver::Version::parse(&particle.version) {
                    options.update_check = Some(neutron_launcher::UpdateCheck {
                        newer: std::sync::Arc::new(move || selfupdate::newer(&packaged, &running)),
                        every: std::time::Duration::from_secs(60),
                    });
                }
            }
            let exit = run(&particle, &core, runtime.as_ref(), &options)?;
            if exit.restart {
                restart();
            }
            Ok(exit.code)
        }
        ["build", dir, rest @ ..] => {
            let env = |name: &str| std::env::var(name).ok().filter(|v| !v.is_empty());
            let mut options = build::Options {
                out: PathBuf::from("dist"),
                format: build::Format::of(build::Target::host()),
                launcher: None,
                sign: None,
                update_url: env("NEUTRON_UPDATE_URL"),
                update_keys: env("NEUTRON_UPDATE_KEYS").map(|k| k.split(',').map(|k| k.trim().to_owned()).filter(|k| !k.is_empty()).collect()).unwrap_or_default(),
            };
            let mut keys = Vec::new();
            let mut it = rest.iter();
            while let Some(a) = it.next() {
                let mut value = || it.next().map(|v| v.to_string()).ok_or(format!("{a} needs a value"));
                match *a {
                    "--out" => options.out = PathBuf::from(value()?),
                    "--target" => options.format = build::Format::of(build::Target::parse(&value()?)?),
                    "--format" => options.format = build::Format::parse(&value()?)?,
                    "--launcher" => options.launcher = Some(PathBuf::from(value()?)),
                    "--sign" => options.sign = Some(value()?),
                    "--update-url" => options.update_url = Some(value()?),
                    "--update-key" => keys.push(value()?),
                    _ => return Err("usage: neutron build <dir> [--out DIR] [--target linux|macos|windows] [--format deb|appimage|dmg|nsis|msix] [--launcher EXE] [--sign IDENTITY] [--update-url URL --update-key HEX...]".into()),
                }
            }
            if !keys.is_empty() {
                options.update_keys = keys;
            }
            println!("{}", build::build(&PathBuf::from(dir), &options)?.display());
            Ok(0)
        }
        ["update", rest @ ..] => {
            let mut options = update::Options {
                channel: "stable".into(),
                root: store.roots.first().cloned().ok_or("no core root")?,
                dry_run: false,
                scheduled: false,
            };
            let mut it = rest.iter();
            while let Some(a) = it.next() {
                match *a {
                    "--channel" => options.channel = it.next().ok_or("--channel needs a value")?.to_string(),
                    "--root" => options.root = PathBuf::from(it.next().ok_or("--root needs a value")?),
                    "--dry-run" => options.dry_run = true,
                    "--scheduled" => options.scheduled = true,
                    other => return Err(format!("unknown option {other}")),
                }
            }
            let result = update::update(&store, &neutron_launcher::particle::data_dir(), &options);
            if options.scheduled {
                schedule::record_run(&result);
            }
            result
        }
        ["schedule", "install", rest @ ..] => {
            schedule::check_default_store()?;
            let (mut exe, mut channel, mut root) = (None, "stable".to_string(), None);
            let mut it = rest.iter();
            while let Some(a) = it.next() {
                let mut value = || it.next().map(|v| v.to_string()).ok_or(format!("{a} needs a value"));
                match *a {
                    "--exe" => exe = Some(PathBuf::from(value()?)),
                    "--channel" => channel = value()?,
                    "--root" => root = Some(PathBuf::from(value()?)),
                    _ => return Err("usage: neutron schedule install [--exe PATH] [--channel NAME] [--root DIR]".into()),
                }
            }
            let exe = match exe {
                Some(e) => std::path::absolute(&e).map_err(|err| format!("{}: {err}", e.display()))?,
                None => schedule::this_exe()?,
            };
            // The user's channel, from NEUTRON_UPDATE_URL and NEUTRON_UPDATE_KEYS.
            let users = schedule::UserChannel::from_env(channel, root)?;
            schedule::install(&exe, users.as_ref())?;
            println!("neutron update runs every {} hours: {}", schedule::INTERVAL_HOURS, exe.display());
            match schedule::saved_channel() {
                Some(Ok(c)) => println!("it updates your channel {} at {} into {}", c.name, c.url, c.root.display()),
                Some(Err(e)) => eprintln!("neutron: saved channel: {e}"),
                None => println!("it updates the cores apps installed; set NEUTRON_UPDATE_URL and NEUTRON_UPDATE_KEYS to add your channel"),
            }
            Ok(0)
        }
        ["schedule", "remove"] => {
            schedule::check_default_store()?;
            schedule::remove().map(|()| 0)
        }
        ["schedule", "status"] => {
            print!("{}", schedule::status()?);
            Ok(0)
        }
        ["resolve", dir] => {
            let particle = Particle::load(&PathBuf::from(dir))?;
            let core = resolve_core(&particle, &store)?;
            println!("{}", core.dir.display());
            Ok(0)
        }
        ["cores", "list"] => {
            for c in store.list() {
                println!("{}\t{}\t{}", c.info.engine, c.info.version, c.dir.display());
            }
            Ok(0)
        }
        ["cores", "install", src, rest @ ..] => {
            let root = match rest {
                ["--root", r] => PathBuf::from(r),
                [] => store.roots.first().cloned().ok_or("no core root")?,
                _ => return Err("usage: neutron cores install <dir> [--root DIR]".into()),
            };
            let core = store.install_dir(&PathBuf::from(src), &root).map_err(|e| e.to_string())?;
            // Installed by hand: no channel updates or revokes it.
            neutron_update::forget_core(&root, &neutron_manager::InstalledCore::dir_name(&core.info)).map_err(|e| e.to_string())?;
            println!("{}", core.dir.display());
            Ok(0)
        }
        ["cores", "remove", name] => {
            let core = store
                .list()
                .into_iter()
                .find(|c| format!("{}-{}", c.info.engine, c.info.version) == *name)
                .ok_or_else(|| format!("no installed core {name}"))?;
            store.remove(&core).map_err(|e| e.to_string())?;
            if let Some(root) = core.dir.parent() {
                neutron_update::forget_core(root, name).map_err(|e| e.to_string())?;
            }
            Ok(0)
        }
        _ => Err("usage: neutron --version | run <dir> | resolve <dir> | build <dir> [--out DIR] [--format FORMAT] | cores list | cores install <dir> [--root DIR] | cores remove <engine>-<version> | update [--channel NAME] [--root DIR] [--dry-run] [--scheduled] | schedule install [--exe PATH] [--channel NAME] [--root DIR] | schedule remove | schedule status".into()),
    }
}
