//! `neutron`: run particles and manage cores.
//!
//!   neutron run <particle dir> [--debug-port N] [-- host switches...]
//!   neutron cores list
//!   neutron cores install <prepared core dir> [--root DIR]
//!   neutron cores remove <engine>-<version>
//!   neutron resolve <particle dir>
//!   neutron build <particle dir> [--out DIR] [--target linux|macos|windows] [--launcher EXE] [--sign IDENTITY]
//!
//! Run with no arguments from an app `neutron build` made, it runs the
//! particle packaged beside it.
//!   neutron update [--channel NAME] [--root DIR] [--dry-run]

mod build;
mod update;

use neutron_launcher::{particle::Particle, resolve_core, resolve_runtime, run, Options};
use neutron_manager::Store;
use std::path::PathBuf;
use std::process::ExitCode;

fn main() -> ExitCode {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    // macOS gives apps opened from Finder on old systems a -psn_ argument.
    args.retain(|a| !a.starts_with("-psn_"));
    if args.is_empty() {
        if let Some(dir) = bundled_particle() {
            args = vec!["run".into(), dir.to_string_lossy().into_owned()];
        }
    }
    match dispatch(&args) {
        Ok(code) => ExitCode::from(code.clamp(0, 255) as u8),
        Err(e) => {
            eprintln!("neutron: {e}");
            ExitCode::from(1)
        }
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
        ["run", dir, rest @ ..] => {
            let particle = Particle::load(&PathBuf::from(dir))?;
            let core = resolve_core(&particle, &store)?;
            let runtime = resolve_runtime(&particle, &store)?;
            let mut options = Options::default();
            let mut it = rest.iter();
            while let Some(a) = it.next() {
                match *a {
                    "--debug-port" => options.debug_port = Some(it.next().ok_or("--debug-port needs a value")?.parse().map_err(|_| "bad port")?),
                    "--" => options.host_args.extend(it.by_ref().map(|s| s.to_string())),
                    other => return Err(format!("unknown option {other}")),
                }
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
            run(&particle, &core, runtime.as_ref(), &options)
        }
        ["build", dir, rest @ ..] => {
            let mut options = build::Options { out: PathBuf::from("dist"), target: build::Target::host(), launcher: None, sign: None };
            let mut it = rest.iter();
            while let Some(a) = it.next() {
                let mut value = || it.next().map(|v| v.to_string()).ok_or(format!("{a} needs a value"));
                match *a {
                    "--out" => options.out = PathBuf::from(value()?),
                    "--target" => options.target = build::Target::parse(&value()?)?,
                    "--launcher" => options.launcher = Some(PathBuf::from(value()?)),
                    "--sign" => options.sign = Some(value()?),
                    _ => return Err("usage: neutron build <dir> [--out DIR] [--target linux|macos|windows] [--launcher EXE] [--sign IDENTITY]".into()),
                }
            }
            println!("{}", build::build(&PathBuf::from(dir), &options)?.display());
            Ok(0)
        }
        ["update", rest @ ..] => {
            let mut options = update::Options {
                channel: "stable".into(),
                root: store.roots.first().cloned().ok_or("no core root")?,
                dry_run: false,
            };
            let mut it = rest.iter();
            while let Some(a) = it.next() {
                match *a {
                    "--channel" => options.channel = it.next().ok_or("--channel needs a value")?.to_string(),
                    "--root" => options.root = PathBuf::from(it.next().ok_or("--root needs a value")?),
                    "--dry-run" => options.dry_run = true,
                    other => return Err(format!("unknown option {other}")),
                }
            }
            update::update(&store, &neutron_launcher::particle::data_dir(), &options)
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
            Ok(0)
        }
        _ => Err("usage: neutron run <dir> | resolve <dir> | build <dir> [--out DIR] | cores list | cores install <dir> [--root DIR] | cores remove <engine>-<version> | update [--channel NAME] [--root DIR] [--dry-run]".into()),
    }
}
