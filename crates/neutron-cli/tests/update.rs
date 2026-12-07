//! Runs `neutron update` against a signed channel served from local files.

use neutron_update::{current_platform, sign_manifest, unix_now, SecretKey};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

struct Env {
    _tmp: tempfile::TempDir,
    dir: PathBuf,
    key: SecretKey,
}

impl Env {
    fn new() -> Env {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().to_path_buf();
        for d in ["cores", "data", "server"] {
            fs::create_dir_all(dir.join(d)).unwrap();
        }
        Env { _tmp: tmp, dir, key: SecretKey::generate() }
    }

    fn neutron(&self, args: &[&str], keys: &str) -> Output {
        Command::new(env!("CARGO_BIN_EXE_neutron"))
            .args(args)
            .env("NEUTRON_CORES", self.dir.join("cores"))
            .env("NEUTRON_DATA", self.dir.join("data"))
            .env("NEUTRON_UPDATE_URL", file_url(&self.dir.join("server")))
            .env("NEUTRON_UPDATE_KEYS", keys)
            .env("NEUTRON_UPDATE_ALLOW_FILE", "1")
            .output()
            .unwrap()
    }

    fn update(&self, args: &[&str]) -> Output {
        let mut all = vec!["update"];
        all.extend_from_slice(args);
        self.neutron(&all, &self.key.public().to_hex())
    }

    /// Writes a core archive for `version` to the server and returns its
    /// manifest entry.
    fn core_release(&self, version: &str, insecure: bool) -> Value {
        let name = format!("chromium-{version}.tar.gz");
        let bytes = core_archive(version);
        fs::write(self.dir.join("server").join(&name), &bytes).unwrap();
        let mut r = json!({
            "engine": "chromium",
            "version": version,
            "archives": { current_platform(): {
                "url": file_url(&self.dir.join("server").join(&name)),
                "sha256": hex::encode(Sha256::digest(&bytes)),
                "size": bytes.len(),
            } },
        });
        if insecure {
            r["insecure"] = true.into();
            r["advisory"] = "CVE-2026-0001".into();
        }
        r
    }

    fn publish(&self, serial: u64, cores: Vec<Value>) {
        let now = unix_now();
        let m = json!({ "format": 1, "channel": "stable", "serial": serial, "issued": now - 60, "expires": now + 7 * 86_400, "cores": cores });
        let bytes = serde_json::to_vec_pretty(&m).unwrap();
        fs::write(self.dir.join("server/stable.json"), &bytes).unwrap();
        fs::write(self.dir.join("server/stable.json.sig"), sign_manifest(&bytes, &[&self.key])).unwrap();
    }

    fn installed(&self) -> Vec<String> {
        let mut v: Vec<String> = fs::read_dir(self.dir.join("cores"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with("chromium-"))
            .collect();
        v.sort();
        v
    }
}

fn file_url(p: &Path) -> String {
    format!("file:///{}", p.display().to_string().replace('\\', "/").trim_start_matches('/'))
}

fn core_archive(version: &str) -> Vec<u8> {
    let mut tar = tar::Builder::new(flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast()));
    let core_json = json!({ "engine": "chromium", "version": version, "host": "host" }).to_string();
    for (name, data, mode) in [("core.json", core_json.as_bytes(), 0o644), ("host", b"#!/bin/sh\n".as_slice(), 0o755)] {
        let mut h = tar::Header::new_gnu();
        h.set_size(data.len() as u64);
        h.set_mode(mode);
        h.set_cksum();
        tar.append_data(&mut h, name, data).unwrap();
    }
    tar.into_inner().unwrap().finish().unwrap()
}

fn text(o: &Output) -> String {
    format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr))
}

#[test]
fn installs_updates_and_rolls_back_revoked_cores() {
    let env = Env::new();
    // A core installed by hand, before any update.
    let src = env.dir.join("src");
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join("core.json"), json!({ "engine": "chromium", "version": "156.0.1.1", "host": "host" }).to_string()).unwrap();
    fs::write(src.join("host"), "x").unwrap();
    let out = env.neutron(&["cores", "install", src.to_str().unwrap()], "");
    assert!(out.status.success(), "{}", text(&out));

    // A patch release in the same major is installed; the old one stays as
    // the rollback copy.
    let patch = env.core_release("156.0.2.1", false);
    env.publish(1, vec![patch.clone()]);
    let dry = env.update(&["--dry-run"]);
    assert!(dry.status.success(), "{}", text(&dry));
    assert!(text(&dry).contains("would install chromium-156.0.2.1"), "{}", text(&dry));
    assert_eq!(env.installed(), ["chromium-156.0.1.1"]);
    let out = env.update(&[]);
    assert!(out.status.success(), "{}", text(&out));
    assert_eq!(env.installed(), ["chromium-156.0.1.1", "chromium-156.0.2.1"]);

    // An untrusted key changes nothing and fails.
    let other = SecretKey::generate().public().to_hex();
    let out = env.neutron(&["update"], &other);
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    assert!(text(&out).contains("not signed by a trusted key"), "{}", text(&out));

    // The patch is revoked: it is removed, and the revocation is recorded
    // for the launcher.
    let mut revoked = patch;
    revoked["insecure"] = true.into();
    revoked["advisory"] = "CVE-2026-0001".into();
    env.publish(2, vec![revoked]);
    let out = env.update(&[]);
    assert!(out.status.success(), "{}", text(&out));
    assert!(text(&out).contains("insecure chromium-156.0.2.1: CVE-2026-0001"), "{}", text(&out));
    assert_eq!(env.installed(), ["chromium-156.0.1.1"]);
    let list: Vec<String> = serde_json::from_slice(&fs::read(env.dir.join("cores/revoked.json")).unwrap()).unwrap();
    assert_eq!(list, ["chromium-156.0.2.1"]);

    // A replayed older manifest is refused.
    env.publish(1, vec![env.core_release("156.0.2.1", false)]);
    let out = env.update(&[]);
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    assert_eq!(env.installed(), ["chromium-156.0.1.1"]);
}

#[test]
fn needs_a_server_and_keys() {
    let out = Command::new(env!("CARGO_BIN_EXE_neutron"))
        .arg("update")
        .env_remove("NEUTRON_UPDATE_URL")
        .env("NEUTRON_CORES", std::env::temp_dir().join("neutron-cli-test-none"))
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(text(&out).contains("NEUTRON_UPDATE_URL is not set"), "{}", text(&out));
}

/// A scheduled run has no NEUTRON_UPDATE_URL; it updates from the user's
/// channel that `neutron schedule install` saved in schedule.json.
#[test]
fn scheduled_run_uses_the_saved_channel() {
    let env = Env::new();
    // Updates patch the majors already installed.
    let src = env.dir.join("src");
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join("core.json"), json!({ "engine": "chromium", "version": "156.0.1.1", "host": "host" }).to_string()).unwrap();
    fs::write(src.join("host"), "x").unwrap();
    assert!(env.neutron(&["cores", "install", src.to_str().unwrap()], "").status.success());
    env.publish(1, vec![env.core_release("156.0.2.1", false)]);
    let scheduled = || {
        Command::new(env!("CARGO_BIN_EXE_neutron"))
            .args(["update", "--scheduled"])
            .env("NEUTRON_CORES", env.dir.join("cores"))
            .env("NEUTRON_DATA", env.dir.join("data"))
            .env_remove("NEUTRON_UPDATE_URL")
            .env_remove("NEUTRON_UPDATE_KEYS")
            .env_remove("NEUTRON_UPDATE_ALLOW_FILE")
            .output()
            .unwrap()
    };
    let out = scheduled();
    assert!(out.status.success() && text(&out).contains("nothing to update"), "{}", text(&out));
    assert_eq!(env.installed(), ["chromium-156.0.1.1"]);

    let marker = env.dir.join("cores/.neutron-update/schedule.json");
    fs::create_dir_all(marker.parent().unwrap()).unwrap();
    let channel = json!({ "url": file_url(&env.dir.join("server")), "keys": [env.key.public().to_hex()], "name": "stable", "root": env.dir.join("cores"), "allowFile": true });
    fs::write(&marker, json!({ "exe": "/x", "channel": channel }).to_string()).unwrap();
    let out = scheduled();
    assert!(out.status.success(), "{}", text(&out));
    assert_eq!(env.installed(), ["chromium-156.0.1.1", "chromium-156.0.2.1"]);

    // The saved keys are what is trusted, not any key.
    let mut wrong = channel.clone();
    wrong["keys"] = json!([SecretKey::generate().public().to_hex()]);
    fs::write(&marker, json!({ "exe": "/x", "channel": wrong }).to_string()).unwrap();
    env.publish(2, vec![env.core_release("156.0.3.1", false)]);
    let out = scheduled();
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    assert!(text(&out).contains("not signed by a trusted key"), "{}", text(&out));
    assert_eq!(env.installed(), ["chromium-156.0.1.1", "chromium-156.0.2.1"]);

    // A damaged schedule.json is an error, not "no channel saved".
    fs::write(&marker, "{\"exe\": \"/x\", \"chan").unwrap();
    let out = scheduled();
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    assert!(text(&out).contains("schedule.json"), "{}", text(&out));
}

/// `neutron run` on a machine without the particle's core: the core comes
/// from the channel in the particle's `.neutron-channel.json`, as in a
/// package `neutron build` made.
#[test]
fn run_installs_a_missing_core_from_the_particle_channel() {
    let env = Env::new();
    let particle = env.dir.join("particle");
    fs::create_dir_all(particle.join("app")).unwrap();
    fs::write(
        particle.join("particle.json"),
        json!({ "id": "dev.neutron.test.first-run", "name": "First Run", "version": "1.0.0", "engine": { "chromium": "^156" } }).to_string(),
    )
    .unwrap();
    // The newest release in range is installed: not the newer major, and not
    // the insecure one.
    env.publish(1, vec![env.core_release("156.0.1.1", false), env.core_release("156.0.9.1", true), env.core_release("157.0.0.1", false)]);
    let run = |key: &str| {
        let channel = json!({ "url": file_url(&env.dir.join("server")), "keys": [key], "channel": "stable" });
        fs::write(particle.join(".neutron-channel.json"), channel.to_string()).unwrap();
        Command::new(env!("CARGO_BIN_EXE_neutron"))
            .args(["run", particle.to_str().unwrap(), "--install-cores"])
            .env("NEUTRON_CORES", env.dir.join("cores"))
            .env("NEUTRON_DATA", env.dir.join("data"))
            .env_remove("NEUTRON_UPDATE_URL")
            .env("NEUTRON_UPDATE_ALLOW_FILE", "1")
            .output()
            .unwrap()
    };

    // A channel signed by another key installs nothing.
    let out = run(&SecretKey::generate().public().to_hex());
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    assert!(text(&out).contains("not signed by a trusted key"), "{}", text(&out));
    assert!(env.installed().is_empty());

    let out = run(&env.key.public().to_hex());
    assert!(text(&out).contains("needs chromium 156.0.1.1"), "{}", text(&out));
    assert_eq!(env.installed(), ["chromium-156.0.1.1"]);
    // A package's channel speaks for its own install only: its insecure
    // 156.0.9.1 revokes nothing for other particles, and `neutron update`
    // is not told to follow it.
    assert!(!env.dir.join("cores/revoked.json").exists());
    assert!(!env.dir.join("cores/channels.json").exists());

    // Without --install-cores (a directory run by hand), the particle's own
    // channel is not used.
    let bare = Command::new(env!("CARGO_BIN_EXE_neutron"))
        .args(["run", particle.to_str().unwrap()])
        .env("NEUTRON_CORES", env.dir.join("no-cores"))
        .env_remove("NEUTRON_UPDATE_URL")
        .env("NEUTRON_UPDATE_ALLOW_FILE", "1")
        .output()
        .unwrap();
    assert!(text(&bare).contains("no installed core satisfies"), "{}", text(&bare));
    assert!(!env.dir.join("no-cores").exists());

    // Once installed, the channel is not needed.
    fs::remove_file(env.dir.join("server/stable.json")).unwrap();
    let out = run(&env.key.public().to_hex());
    assert!(!text(&out).contains("release channel"), "{}", text(&out));
    assert_eq!(env.installed(), ["chromium-156.0.1.1"]);

    // `neutron update` keeps it updated from the app's channel, without a
    // channel of the user's: a patch goes in, and the core the app's
    // channel marks insecure (its own) is rolled back.
    let update = |url: Option<(&Path, &str)>| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_neutron"));
        cmd.arg("update").env("NEUTRON_CORES", env.dir.join("cores")).env("NEUTRON_DATA", env.dir.join("data")).env("NEUTRON_UPDATE_ALLOW_FILE", "1");
        match url {
            Some((dir, key)) => cmd.env("NEUTRON_UPDATE_URL", file_url(dir)).env("NEUTRON_UPDATE_KEYS", key),
            None => cmd.env_remove("NEUTRON_UPDATE_URL"),
        };
        cmd.output().unwrap()
    };
    let mut revoked = env.core_release("156.0.1.1", false);
    revoked["insecure"] = true.into();
    env.publish(2, vec![revoked, env.core_release("156.0.2.1", false)]);
    let out = update(None);
    assert!(out.status.success(), "{}", text(&out));
    assert!(text(&out).contains("install chromium-156.0.2.1"), "{}", text(&out));
    assert_eq!(env.installed(), ["chromium-156.0.2.1"]);
    // Removed, but not revoked: revoked.json is shared by every channel.
    assert!(!env.dir.join("cores/revoked.json").exists());
    let sources: Value = serde_json::from_slice(&fs::read(env.dir.join("cores/sources.json")).unwrap()).unwrap();
    assert!(sources.get("chromium-156.0.2.1").is_some(), "{sources}");

    // The user's own channel leaves the app's cores alone: it offers a
    // newer patch of the same major, which is not installed beside them.
    let official = env.dir.join("official");
    fs::create_dir_all(&official).unwrap();
    let key = SecretKey::generate();
    let now = unix_now();
    let mut patch = env.core_release("156.0.3.1", false);
    patch["archives"][current_platform()]["url"] = file_url(&env.dir.join("server/chromium-156.0.3.1.tar.gz")).into();
    let m = json!({ "format": 1, "channel": "stable", "serial": 1, "issued": now - 60, "expires": now + 86_400, "cores": [patch] });
    let bytes = serde_json::to_vec(&m).unwrap();
    fs::write(official.join("stable.json"), &bytes).unwrap();
    fs::write(official.join("stable.json.sig"), sign_manifest(&bytes, &[&key])).unwrap();
    let out = update(Some((&official, &key.public().to_hex())));
    assert!(out.status.success(), "{}", text(&out));
    assert_eq!(env.installed(), ["chromium-156.0.2.1"]);

    // The app's channel also collects its unused cores: after two more
    // patches, the newest and the rollback copy stay, and 156.0.2.1, never
    // used, goes.
    env.publish(3, vec![env.core_release("156.0.4.1", false)]);
    let out = update(None);
    assert!(out.status.success(), "{}", text(&out));
    assert_eq!(env.installed(), ["chromium-156.0.2.1", "chromium-156.0.4.1"]);
    env.publish(4, vec![env.core_release("156.0.4.1", false), env.core_release("156.0.5.1", false)]);
    let out = update(None);
    assert!(out.status.success(), "{}", text(&out));
    assert!(text(&out).contains("removed unused chromium-156.0.2.1"), "{}", text(&out));
    assert_eq!(env.installed(), ["chromium-156.0.4.1", "chromium-156.0.5.1"]);
}

/// Two apps with their own channels: one app's channel neither replaces,
/// claims, revokes, nor removes the other's core, even when it lists the
/// same version.
#[test]
fn app_channels_touch_only_their_own_cores() {
    let env = Env::new();
    let b_server = env.dir.join("server-b");
    fs::create_dir_all(&b_server).unwrap();
    let b_key = SecretKey::generate();
    let particle = |name: &str, range: &str, server: &Path, key: &SecretKey| {
        let dir = env.dir.join(name);
        fs::create_dir_all(dir.join("app")).unwrap();
        let id = format!("dev.neutron.test.{name}");
        fs::write(dir.join("particle.json"), json!({ "id": id, "name": name, "version": "1.0.0", "engine": { "chromium": range } }).to_string()).unwrap();
        let channel = json!({ "url": file_url(server), "keys": [key.public().to_hex()], "channel": "stable" });
        fs::write(dir.join(".neutron-channel.json"), channel.to_string()).unwrap();
        dir
    };
    let a = particle("a", "~156.0.1", &env.dir.join("server"), &env.key);
    let b = particle("b", "~156.0.2", &b_server, &b_key);
    let neutron = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_neutron"))
            .args(args)
            .env("NEUTRON_CORES", env.dir.join("cores"))
            .env("NEUTRON_DATA", env.dir.join("data"))
            .env_remove("NEUTRON_UPDATE_URL")
            .env("NEUTRON_UPDATE_ALLOW_FILE", "1")
            .output()
            .unwrap()
    };
    let start = |p: &Path| neutron(&["run", p.to_str().unwrap(), "--install-cores"]);
    let owner = |name: &str| {
        let sources: Value = serde_json::from_slice(&fs::read(env.dir.join("cores/sources.json")).unwrap()).unwrap();
        sources[name]["url"].as_str().map(str::to_owned)
    };

    env.publish(1, vec![env.core_release("156.0.1.1", false)]);
    let now = unix_now();
    let m = json!({ "format": 1, "channel": "stable", "serial": 1, "issued": now - 60, "expires": now + 86_400, "cores": [env.core_release("156.0.2.1", false)] });
    let bytes = serde_json::to_vec(&m).unwrap();
    fs::write(b_server.join("stable.json"), &bytes).unwrap();
    fs::write(b_server.join("stable.json.sig"), sign_manifest(&bytes, &[&b_key])).unwrap();
    start(&a);
    start(&b);
    assert_eq!(env.installed(), ["chromium-156.0.1.1", "chromium-156.0.2.1"]);
    assert_eq!(owner("chromium-156.0.2.1"), Some(file_url(&b_server)));

    // A's channel lists B's version too: A does not replace or claim it.
    env.publish(2, vec![env.core_release("156.0.1.1", false), env.core_release("156.0.2.1", false)]);
    let out = neutron(&["update"]);
    assert!(out.status.success(), "{}", text(&out));
    assert!(text(&out).contains("not doing install chromium-156.0.2.1"), "{}", text(&out));
    assert_eq!(owner("chromium-156.0.2.1"), Some(file_url(&b_server)));

    // A marks both insecure: only A's own core goes, and nothing is revoked
    // for B, whose app still starts.
    let insecure = |v: &str| {
        let mut r = env.core_release(v, false);
        r["insecure"] = true.into();
        r
    };
    env.publish(3, vec![insecure("156.0.1.1"), insecure("156.0.2.1")]);
    let out = neutron(&["update"]);
    assert!(out.status.success(), "{}", text(&out));
    assert!(text(&out).contains("removed insecure chromium-156.0.1.1"), "{}", text(&out));
    assert_eq!(env.installed(), ["chromium-156.0.2.1"]);
    assert!(!env.dir.join("cores/revoked.json").exists());
    let out = start(&b);
    assert!(!text(&out).contains("no installed core"), "{}", text(&out));

    // The user's channel still speaks for every core: it reports and
    // revokes an app's core it marks insecure.
    let official = env.dir.join("official");
    fs::create_dir_all(&official).unwrap();
    let key = SecretKey::generate();
    let m = json!({ "format": 1, "channel": "stable", "serial": 1, "issued": now - 60, "expires": now + 86_400, "cores": [insecure("156.0.2.1")] });
    let bytes = serde_json::to_vec(&m).unwrap();
    fs::write(official.join("stable.json"), &bytes).unwrap();
    fs::write(official.join("stable.json.sig"), sign_manifest(&bytes, &[&key])).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_neutron"))
        .arg("update")
        .env("NEUTRON_CORES", env.dir.join("cores"))
        .env("NEUTRON_DATA", env.dir.join("data"))
        .env("NEUTRON_UPDATE_URL", file_url(&official))
        .env("NEUTRON_UPDATE_KEYS", key.public().to_hex())
        .env("NEUTRON_UPDATE_ALLOW_FILE", "1")
        .output()
        .unwrap();
    assert!(text(&out).contains("insecure chromium-156.0.2.1"), "{}", text(&out));
    let list: Vec<String> = serde_json::from_slice(&fs::read(env.dir.join("cores/revoked.json")).unwrap()).unwrap();
    assert_eq!(list, ["chromium-156.0.2.1"]);
}

/// A packaged particle updates itself from its package's channel: `neutron
/// update` installs a newer version per user, the package's start runs it,
/// and an uninstalled package's updates go.
#[test]
fn packaged_particle_updates_from_its_channel() {
    let env = Env::new();
    let id = "dev.neutron.test.self-update";
    let particle_json_for = |version: &str, major: &str| json!({ "id": id, "name": "Self Update", "version": version, "engine": { "chromium": major } }).to_string();
    let particle_json = |version: &str| particle_json_for(version, "^156");
    let package = env.dir.join("package");
    fs::create_dir_all(package.join("app")).unwrap();
    fs::write(package.join("particle.json"), particle_json("1.0.0")).unwrap();
    let channel = json!({ "url": file_url(&env.dir.join("server")), "keys": [env.key.public().to_hex()], "channel": "stable" });
    fs::write(package.join(".neutron-channel.json"), channel.to_string()).unwrap();

    // Publishes particle `version` (an archive whose particle.json says
    // `says`) and core 156.0.1.1.
    let publish = |serial: u64, version: &str, pj: String| {
        let mut tar = tar::Builder::new(flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast()));
        for (name, data) in [("particle.json", pj.as_bytes()), ("app/index.html", version.as_bytes()), (".neutron-channel.json", b"{}".as_slice())] {
            let mut h = tar::Header::new_gnu();
            h.set_size(data.len() as u64);
            h.set_mode(0o644);
            h.set_cksum();
            tar.append_data(&mut h, name, data).unwrap();
        }
        let bytes = tar.into_inner().unwrap().finish().unwrap();
        let path = env.dir.join("server").join(format!("p-{version}.tar.gz"));
        fs::write(&path, &bytes).unwrap();
        let now = unix_now();
        let m = json!({ "format": 1, "channel": "stable", "serial": serial, "issued": now - 60, "expires": now + 86_400,
            "cores": [env.core_release("156.0.1.1", false)],
            "particles": [{ "id": id, "version": version, "url": file_url(&path), "sha256": hex::encode(Sha256::digest(&bytes)), "size": bytes.len() }] });
        let bytes = serde_json::to_vec(&m).unwrap();
        fs::write(env.dir.join("server/stable.json"), &bytes).unwrap();
        fs::write(env.dir.join("server/stable.json.sig"), sign_manifest(&bytes, &[&env.key])).unwrap();
    };
    let neutron = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_neutron"))
            .args(args)
            .env("NEUTRON_CORES", env.dir.join("cores"))
            .env("NEUTRON_DATA", env.dir.join("data"))
            .env_remove("NEUTRON_UPDATE_URL")
            .env("NEUTRON_UPDATE_ALLOW_FILE", "1")
            .output()
            .unwrap()
    };
    let start = || neutron(&["run", package.to_str().unwrap(), "--install-cores"]);
    let versions = env.dir.join("data/particles").join(id).join("versions");
    // Versions from every channel, as "<channel dir>/<version>" paths.
    let paths = || {
        let mut v: Vec<PathBuf> = fs::read_dir(&versions)
            .map(|r| r.flatten().flat_map(|c| fs::read_dir(c.path()).into_iter().flatten().flatten().map(|e| e.path())).collect())
            .unwrap_or_default();
        v.sort();
        v
    };
    let listed = || paths().iter().map(|p| p.file_name().unwrap().to_string_lossy().into_owned()).collect::<Vec<_>>();

    // The first start installs the core and registers the particle.
    publish(1, "1.0.0", particle_json("1.0.0"));
    let out = start();
    assert!(!text(&out).contains("an update of"), "{}", text(&out));
    assert!(env.dir.join("data/particles").join(id).join("update-source.json").is_file(), "{}", text(&out));

    // An archive that claims another version installs nothing.
    publish(2, "1.1.0", particle_json("1.2.0"));
    let out = neutron(&["update"]);
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    assert!(listed().is_empty(), "{:?}", listed());

    publish(3, "1.1.0", particle_json("1.1.0"));
    let out = neutron(&["update"]);
    assert!(out.status.success(), "{}", text(&out));
    assert!(text(&out).contains(&format!("install particle {id} 1.1.0")), "{}", text(&out));
    assert_eq!(listed(), ["1.1.0"]);
    // It carries the package's channel, not the archive's file.
    let copied: Value = serde_json::from_slice(&fs::read(paths()[0].join(".neutron-channel.json")).unwrap()).unwrap();
    assert_eq!(copied["url"], channel["url"]);
    let out = start();
    assert!(text(&out).contains("running Self Update 1.1.0, an update of the packaged 1.0.0"), "{}", text(&out));

    // An older release is not installed; a newer one replaces 1.1.0.
    publish(4, "0.9.0", particle_json("0.9.0"));
    let out = neutron(&["update"]);
    assert!(out.status.success(), "{}", text(&out));
    assert_eq!(listed(), ["1.1.0"]);
    publish(5, "1.2.0", particle_json("1.2.0"));
    let out = neutron(&["update"]);
    assert!(out.status.success(), "{}", text(&out));
    assert_eq!(listed(), ["1.2.0"]);

    // An update that cannot start (no installed core, and the channel has
    // none for it) gives way to the package.
    publish(6, "1.3.0", particle_json_for("1.3.0", "^999"));
    let out = neutron(&["update"]);
    assert!(out.status.success(), "{}", text(&out));
    assert_eq!(listed(), ["1.3.0"]);
    let out = start();
    assert!(text(&out).contains("not running Self Update 1.3.0") && text(&out).contains("running the packaged 1.0.0"), "{}", text(&out));
    assert!(!text(&out).contains("could not start"), "{}", text(&out));

    // A package as new as the update runs itself, and the update goes.
    fs::write(package.join("particle.json"), particle_json("1.3.0")).unwrap();
    let out = start();
    assert!(!text(&out).contains("an update of"), "{}", text(&out));
    let out = neutron(&["update"]);
    assert!(out.status.success(), "{}", text(&out));
    assert!(listed().is_empty(), "{:?}", listed());

    // (A start records the package's version again.)
    fs::write(package.join("particle.json"), particle_json("1.0.0")).unwrap();
    start();
    let out = neutron(&["update"]);
    assert_eq!(listed(), ["1.3.0"], "{}", text(&out));

    // A second package of the same particle on another channel (a beta
    // build) is registered beside it and leaves its update alone.
    let beta = env.dir.join("beta");
    fs::create_dir_all(beta.join("app")).unwrap();
    fs::write(beta.join("particle.json"), particle_json("1.0.0")).unwrap();
    let beta_channel = json!({ "url": file_url(&env.dir.join("beta-server")), "keys": [env.key.public().to_hex()], "channel": "stable" });
    fs::write(beta.join(".neutron-channel.json"), beta_channel.to_string()).unwrap();
    let out = neutron(&["run", beta.to_str().unwrap(), "--install-cores"]);
    assert!(!text(&out).contains("an update of"), "{}", text(&out));
    let registered: Value = serde_json::from_slice(&fs::read(env.dir.join("data/particles").join(id).join("update-source.json")).unwrap()).unwrap();
    assert_eq!(registered["packages"].as_array().unwrap().len(), 2, "{registered}");
    // Its channel offers the same 1.3.0, which goes in its own directory.
    fs::create_dir_all(env.dir.join("beta-server")).unwrap();
    for f in ["stable.json", "stable.json.sig"] {
        fs::copy(env.dir.join("server").join(f), env.dir.join("beta-server").join(f)).unwrap();
    }
    let out = neutron(&["update"]);
    assert!(out.status.success(), "{}", text(&out));
    assert_eq!(listed(), ["1.3.0", "1.3.0"], "{}", text(&out));
    // Uninstalling the beta forgets it; the other package keeps its update.
    fs::remove_dir_all(&beta).unwrap();
    let out = neutron(&["update"]);
    assert!(out.status.success(), "{}", text(&out));
    assert!(text(&out).contains("removed the updates of"), "{}", text(&out));
    assert_eq!(listed(), ["1.3.0"], "{}", text(&out));
    let out = start();
    assert!(text(&out).contains("not running Self Update 1.3.0"), "{}", text(&out));

    // Uninstalling the last package removes its updates and registration.
    fs::remove_dir_all(&package).unwrap();
    let out = neutron(&["update"]);
    assert!(text(&out).contains(&format!("removed the updates of {id}")), "{}", text(&out));
    assert!(!versions.exists() || listed().is_empty());
    assert!(!env.dir.join("data/particles").join(id).join("update-source.json").exists());

    // A package that stops naming a channel forgets itself on its start;
    // the next update still removes what that channel installed.
    fs::create_dir_all(package.join("app")).unwrap();
    fs::write(package.join("particle.json"), particle_json("1.0.0")).unwrap();
    fs::write(package.join(".neutron-channel.json"), channel.to_string()).unwrap();
    start();
    let out = neutron(&["update"]);
    assert_eq!(listed(), ["1.3.0"], "{}", text(&out));
    fs::remove_file(package.join(".neutron-channel.json")).unwrap();
    start();
    assert!(!env.dir.join("data/particles").join(id).join("update-source.json").exists());
    let out = neutron(&["update"]);
    assert!(out.status.success(), "{}", text(&out));
    assert!(listed().is_empty(), "{:?} {}", listed(), text(&out));
}
