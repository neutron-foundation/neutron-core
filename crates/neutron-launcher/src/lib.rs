//! Starts a particle: resolves its core, starts the core host with the
//! particle's own profile, and acts as the host's controller (see
//! `docs/protocol.md`).

pub mod particle;

use neutron_manager::{InstalledCore, Store};
use neutron_protocol::{self as protocol, Message};
use particle::Particle;
use serde_json::{json, Value};
use std::io::BufWriter;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc;
use std::thread;

#[derive(Debug, Default, Clone)]
pub struct Options {
    /// Remote debugging port for the host (dev mode and tests).
    pub debug_port: Option<u16>,
    /// Extra switches for the host, such as `--no-sandbox`.
    pub host_args: Vec<String>,
}

/// What the launcher reads from its channels.
enum Input {
    Host(Message),
    HostClosed,
}

pub struct Running {
    child: Child,
    stdin: Option<BufWriter<ChildStdin>>,
    inputs: mpsc::Receiver<Input>,
    next_id: i64,
}

impl Running {
    fn send(&mut self, message: &Message) {
        if let Some(stdin) = self.stdin.as_mut() {
            // A write error means the host is gone; HostClosed follows.
            let _ = protocol::write(stdin, &message.to_value());
        }
    }
    fn request(&mut self, method: &str, params: Value) -> i64 {
        let id = self.next_id;
        self.next_id += 1;
        self.send(&Message::Request { id, method: method.into(), params });
        id
    }
}

/// Resolves the particle's core, or explains why none fits.
pub fn resolve_core(particle: &Particle, store: &Store) -> Result<InstalledCore, String> {
    store.resolve(&particle.engines).ok_or_else(|| {
        let wanted: Vec<String> = particle.engines.iter().map(|e| format!("{} {}", e.engine, e.range)).collect();
        let have: Vec<String> = store.list().iter().map(|c| format!("{} {}", c.info.engine, c.info.version)).collect();
        format!(
            "no installed core satisfies {} (installed: {}); install one with `neutron cores install`",
            wanted.join(" or "),
            if have.is_empty() { "none".into() } else { have.join(", ") }
        )
    })
}

/// Starts the core host for a particle.
pub fn start(particle: &Particle, core: &InstalledCore, options: &Options) -> Result<Running, String> {
    let profile = particle.profile_dir();
    std::fs::create_dir_all(&profile).map_err(|e| format!("{}: {e}", profile.display()))?;
    let mut cmd = Command::new(core.host_path());
    cmd.arg(format!("--neutron-particle={}", particle.id))
        .arg(format!("--neutron-profile={}", profile.display()))
        .arg(format!("--neutron-content={}", particle.content.display()));
    for origin in &particle.allow_origins {
        cmd.arg(format!("--neutron-allow-origin={origin}"));
    }
    if let Some(port) = options.debug_port {
        cmd.arg(format!("--neutron-debug-port={port}"));
    }
    cmd.args(&options.host_args).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::inherit());
    let mut child = cmd.spawn().map_err(|e| format!("cannot start {}: {e}", core.host_path().display()))?;
    let stdin = child.stdin.take().map(BufWriter::new);
    let mut stdout = child.stdout.take().expect("piped stdout");
    let (tx, inputs) = mpsc::channel();
    thread::spawn(move || {
        while let Ok(Some(map)) = protocol::read(&mut stdout) {
            if let Some(m) = Message::parse(map) {
                if tx.send(Input::Host(m)).is_err() {
                    return;
                }
            }
        }
        let _ = tx.send(Input::HostClosed);
    });
    Ok(Running { child, stdin, inputs, next_id: 1 })
}

/// Runs a particle until its last window closes. Returns the process exit
/// code.
pub fn run(particle: &Particle, core: &InstalledCore, options: &Options) -> Result<i32, String> {
    let mut r = start(particle, core, options)?;
    let mut windows = 0usize;
    let mut started = false;
    loop {
        let input = r.inputs.recv().unwrap_or(Input::HostClosed);
        match input {
            Input::HostClosed => break,
            Input::Host(Message::Event { name, params }) => match name.as_str() {
                "core.hello" if !started => {
                    started = true;
                    if params["protocol"].as_u64() != Some(protocol::VERSION) {
                        r.stdin = None;
                        return Err(format!("core speaks protocol {}, launcher speaks {}", params["protocol"], protocol::VERSION));
                    }
                    let caps: Vec<&str> = params["capabilities"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
                    let missing: Vec<&String> = particle.requires.iter().filter(|c| !caps.contains(&c.as_str())).collect();
                    if !missing.is_empty() {
                        r.stdin = None;
                        let _ = r.child.wait();
                        return Err(format!("core {} lacks required capabilities: {missing:?}", core.info.engine));
                    }
                    let w = &particle.window;
                    r.request(
                        "window.create",
                        json!({
                            "url": w.url.clone().unwrap_or_else(|| "particle://app/".into()),
                            "title": w.title.clone().unwrap_or_else(|| particle.name.clone()),
                            "width": w.width.unwrap_or(1024),
                            "height": w.height.unwrap_or(720),
                        }),
                    );
                    windows += 1;
                }
                "window.closed" => {
                    windows = windows.saturating_sub(1);
                    if windows == 0 {
                        r.request("app.quit", json!({}));
                    }
                }
                _ => {}
            },
            Input::Host(Message::Request { id, method, params }) => {
                // Without a backend nothing handles page requests.
                let channel = params["channel"].as_str().unwrap_or_default().to_owned();
                r.send(&Message::Response {
                    id,
                    outcome: Err(protocol::error("no_handler", format!("{method}: no handler for channel {channel:?}"))),
                });
            }
            Input::Host(Message::Response { .. }) => {}
        }
    }
    r.stdin = None;
    let status = r.child.wait().map_err(|e| e.to_string())?;
    Ok(status.code().unwrap_or(1))
}
