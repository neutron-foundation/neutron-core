//! Starts a particle: resolves its core (and backend runtime), starts the
//! core host with the particle's own profile, and acts as the host's
//! controller. With a backend, relays between backend and host as described
//! in `docs/backend-api.md`.

// Public for `neutron build`, which makes a particle's installable .app.
pub mod mac_bundle;
pub mod particle;
pub mod progress;
mod restart;
// Public only for tests/tray.rs, which needs the real main thread.
#[doc(hidden)]
pub mod tray;

use neutron_manager::{EngineRequirement, InstalledCore, Store};
use neutron_protocol::{self as protocol, Message};
use particle::Particle;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{BufWriter, Read, Write};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Sender};
use std::thread;
use std::time::{Duration, Instant};

#[derive(Debug, Default, Clone)]
pub struct Options {
    /// Remote debugging port for the host (dev mode and tests).
    pub debug_port: Option<u16>,
    /// Extra switches for the host, such as `--no-sandbox`.
    pub host_args: Vec<String>,
    /// Looks for an update of the particle installed while it runs.
    pub update_check: Option<UpdateCheck>,
}

/// Called every `every` while the particle runs; returns the version of a
/// newer installed update, if there is one. The particle is told once per
/// version (see docs/backend-api.md, `app.updateReady`).
#[derive(Clone)]
pub struct UpdateCheck {
    pub newer: std::sync::Arc<dyn Fn() -> Option<String> + Send + Sync>,
    pub every: Duration,
}

impl std::fmt::Debug for UpdateCheck {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UpdateCheck").field("every", &self.every).finish_non_exhaustive()
    }
}

/// How a particle's run ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Exit {
    /// The process exit code.
    pub code: i32,
    /// The particle (or the user, through the restart prompt) asked to be
    /// started again, to run an update.
    pub restart: bool,
}

enum Input {
    Host(Message),
    HostClosed,
    Backend(Message),
    BackendClosed,
    Tray(tray::TrayEvent),
    /// A newer version of the particle is installed.
    UpdateReady(String),
    /// The restart prompt was answered; `id` is the backend's request, if
    /// it asked.
    PromptAnswered { id: Option<i64>, restart: bool },
}

static PROTOCOL_ERROR: AtomicBool = AtomicBool::new(false);

/// How long a host gets to exit after its stdin closes before it is killed.
const HOST_EXIT_GRACE: Duration = Duration::from_secs(10);

/// Requests the launcher forwards from the backend to the host.
const FORWARDED: &[&str] = &[
    "window.create",
    "window.close",
    "window.setTitle",
    "window.focus",
    "webview.navigate",
    "webview.executeScript",
    "ipc.send",
    "dialog.openFile",
    "menu.popup",
    "menu.setApplicationMenu",
];

/// One side of a framed channel: a writer to the child plus a reader thread
/// feeding what it sends into the launcher's queue.
struct Peer {
    child: Child,
    stdin: Option<Box<dyn Write + Send>>,
}

/// A started child with its protocol writer and reader.
type Spawned = (Child, Box<dyn Write + Send>, Box<dyn Read + Send>);

/// How the protocol reaches a child.
#[derive(Clone, Copy, PartialEq)]
enum Pipes {
    /// On stdin and stdout (core hosts move it off them themselves).
    Stdio,
    /// On fds 3 and 4, with stdin on the null device and stdout on stderr,
    /// so nothing the backend or its children print reaches the protocol.
    /// Unix only; elsewhere this falls back to `Stdio`.
    Dedicated,
}

#[cfg(unix)]
fn spawn_dedicated(cmd: &mut Command) -> std::io::Result<Spawned> {
    use std::os::fd::{AsFd, AsRawFd};
    use std::os::unix::process::CommandExt;
    let (child_in, parent_out) = std::io::pipe()?;
    let (parent_in, child_out) = std::io::pipe()?;
    let (r, w) = (child_in.as_raw_fd(), child_out.as_raw_fd());
    // SAFETY: only async-signal-safe calls between fork and exec.
    unsafe {
        cmd.pre_exec(move || {
            // Copy both ends above 9 first so placing them on 3 and 4 cannot
            // overwrite one with the other; the copies are not close-on-exec.
            let a = libc::fcntl(r, libc::F_DUPFD, 10);
            let b = libc::fcntl(w, libc::F_DUPFD, 10);
            if a < 0 || b < 0 || libc::dup2(a, 3) < 0 || libc::dup2(b, 4) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            libc::close(a);
            libc::close(b);
            Ok(())
        });
    }
    let stderr = std::io::stderr().as_fd().try_clone_to_owned()?;
    cmd.env("NEUTRON_BACKEND_FDS", "3,4").stdin(Stdio::null()).stdout(Stdio::from(stderr)).stderr(Stdio::inherit());
    let child = cmd.spawn()?;
    // Drop the child's ends here, or end of file never arrives.
    drop((child_in, child_out));
    Ok((child, Box::new(BufWriter::new(parent_out)), Box::new(parent_in)))
}

impl Peer {
    fn spawn(mut cmd: Command, pipes: Pipes, tx: Sender<Input>, wrap: fn(Message) -> Input, closed: fn() -> Input) -> Result<Peer, String> {
        let program = format!("{:?}", cmd.get_program());
        let spawned: std::io::Result<Spawned> = match pipes {
            #[cfg(unix)]
            Pipes::Dedicated => spawn_dedicated(&mut cmd),
            _ => cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::inherit()).spawn().map(|mut child| {
                let w: Box<dyn Write + Send> = Box::new(BufWriter::new(child.stdin.take().expect("piped stdin")));
                let r: Box<dyn Read + Send> = Box::new(child.stdout.take().expect("piped stdout"));
                (child, w, r)
            }),
        };
        let (child, stdin, mut stdout) = spawned.map_err(|e| format!("cannot start {program}: {e}"))?;
        let stdin = Some(stdin);
        thread::spawn(move || {
            loop {
                match protocol::read(&mut stdout) {
                    Ok(Some(map)) => {
                        if let Some(m) = Message::parse(map) {
                            if tx.send(wrap(m)).is_err() {
                                return;
                            }
                        }
                    }
                    Ok(None) => break,
                    Err(e) => {
                        // A malformed or oversized frame ends the channel;
                        // say so, and make the launcher exit non-zero.
                        eprintln!("neutron: protocol error from {program}: {e}");
                        PROTOCOL_ERROR.store(true, Ordering::Relaxed);
                        break;
                    }
                }
            }
            let _ = tx.send(closed());
        });
        Ok(Peer { child, stdin })
    }
    fn send(&mut self, message: &Message) {
        if let Some(stdin) = self.stdin.as_mut() {
            // A write error means the peer is gone; its Closed input follows.
            let _ = protocol::write(stdin, &message.to_value());
        }
    }
    fn close_stdin(&mut self) {
        self.stdin = None;
    }
}

/// Resolves the particle's core, or explains why none fits.
pub fn resolve_core(particle: &Particle, store: &Store) -> Result<InstalledCore, String> {
    resolve_any(&particle.engines, store)
}

/// Resolves the backend runtime core, such as `node@^24`.
pub fn resolve_runtime(particle: &Particle, store: &Store) -> Result<Option<InstalledCore>, String> {
    match runtime_requirement(particle)? {
        Some(req) => resolve_any(&[req], store).map(Some),
        None => Ok(None),
    }
}

/// The backend runtime core the particle needs, if it has a backend.
pub fn runtime_requirement(particle: &Particle) -> Result<Option<EngineRequirement>, String> {
    let Some(backend) = &particle.backend else { return Ok(None) };
    let (engine, range) = backend.runtime.split_once('@').unwrap_or((&backend.runtime, "*"));
    let range = semver::VersionReq::parse(range).map_err(|e| format!("backend.runtime {:?}: {e}", backend.runtime))?;
    Ok(Some(EngineRequirement { engine: engine.to_owned(), range }))
}

fn resolve_any(reqs: &[EngineRequirement], store: &Store) -> Result<InstalledCore, String> {
    store.resolve(reqs).ok_or_else(|| {
        let wanted: Vec<String> = reqs.iter().map(|e| format!("{} {}", e.engine, e.range)).collect();
        let have: Vec<String> = store
            .list()
            .iter()
            .map(|c| {
                let revoked = if Store::is_revoked(c) { " (revoked as insecure)" } else { "" };
                format!("{} {}{revoked}", c.info.engine, c.info.version)
            })
            .collect();
        format!(
            "no installed core satisfies {} (installed: {}); install one with `neutron cores install`",
            wanted.join(" or "),
            if have.is_empty() { "none".into() } else { have.join(", ") }
        )
    })
}

fn host_command(particle: &Particle, core: &InstalledCore, options: &Options) -> Result<Command, String> {
    let profile = particle.profile_dir();
    neutron_manager::create_private_dir(&profile).map_err(|e| format!("{}: {e}", profile.display()))?;
    // On macOS the particle's own app bundle gives it its name in the menu
    // bar, Dock, and permission prompts.
    let host = if cfg!(target_os = "macos") && core.info.bundle_host { mac_bundle::prepare(particle, &core.host_path())? } else { core.host_path() };
    let mut cmd = Command::new(host);
    cmd.arg(format!("--neutron-particle={}", particle.id))
        .arg(format!("--neutron-profile={}", profile.display()))
        .arg(format!("--neutron-name={}", particle.name))
        .arg(format!("--neutron-content={}", particle.content.display()));
    for origin in &particle.allow_origins {
        cmd.arg(format!("--neutron-allow-origin={origin}"));
    }
    if let Some(port) = options.debug_port {
        cmd.arg(format!("--neutron-debug-port={port}"));
    }
    cmd.args(&options.host_args);
    Ok(cmd)
}

fn backend_command(particle: &Particle, runtime: &InstalledCore) -> Command {
    let backend = particle.backend.as_ref().expect("backend");
    let mut cmd = Command::new(runtime.host_path());
    // The Node runtime core ships the SDK, which maps '@neutron/api' and
    // 'electron' for the backend.
    let register = runtime.dir.join("sdk").join("js").join("register.mjs");
    if runtime.info.engine == "node" {
        if register.exists() {
            cmd.arg("--import").arg(url_of(&register));
        }
        // Like Electron's main process: an unhandled rejection is reported,
        // not fatal, so a page cannot crash the app with a bad argument.
        cmd.arg("--unhandled-rejections=warn-with-error-code");
    }
    // Known before the core starts, so the Electron shim can answer
    // app.getName(), getVersion(), and getPath('userData') synchronously.
    cmd.env("NEUTRON_APP_ID", &particle.id)
        .env("NEUTRON_APP_NAME", &particle.name)
        .env("NEUTRON_APP_VERSION", &particle.version)
        .env("NEUTRON_APP_DATA_DIR", data_dir_of(particle));
    cmd.arg(&backend.entry).current_dir(&particle.dir);
    // An installed particle's launcher has no console (neutron build makes
    // it a GUI program), and a console runtime it starts would open a
    // console window of its own.
    #[cfg(windows)]
    if unsafe { windows_sys::Win32::System::Console::GetConsoleWindow() }.is_null() {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW);
    }
    cmd
}

fn url_of(path: &std::path::Path) -> String {
    let s = path.to_string_lossy().replace('\\', "/");
    let encoded: String = s
        .bytes()
        .map(|b| if b.is_ascii_alphanumeric() || b"/-_.~:".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") })
        .collect();
    if encoded.starts_with('/') { format!("file://{encoded}") } else { format!("file:///{encoded}") }
}

pub fn data_dir_of(particle: &Particle) -> PathBuf {
    particle::data_dir().join("particles").join(&particle.id).join("data")
}

/// Runs a particle until it quits.
pub fn run(particle: &Particle, core: &InstalledCore, runtime: Option<&InstalledCore>, options: &Options) -> Result<Exit, String> {
    // On macOS the tray needs the main thread, so the relay moves off it.
    tray::run_on_worker(|| relay(particle, core, runtime, options))
}

fn relay(particle: &Particle, core: &InstalledCore, runtime: Option<&InstalledCore>, options: &Options) -> Result<Exit, String> {
    // Held until the particle exits, so updates never remove a core it runs on.
    let _leases = [Some(core), runtime]
        .into_iter()
        .flatten()
        .map(|c| c.lease().map_err(|e| format!("{}: {e}", c.dir.display())))
        .collect::<Result<Vec<_>, _>>()?;
    let (tx, inputs) = mpsc::channel();
    let mut host = Peer::spawn(host_command(particle, core, options)?, Pipes::Stdio, tx.clone(), Input::Host, || Input::HostClosed)?;
    let mut backend = None;
    if let Some(runtime) = runtime {
        let spawned = neutron_manager::create_private_dir(&data_dir_of(particle))
            .map_err(|e| e.to_string())
            .and_then(|_| Peer::spawn(backend_command(particle, runtime), Pipes::Dedicated, tx.clone(), Input::Backend, || Input::BackendClosed));
        match spawned {
            Ok(b) => backend = Some(b),
            Err(e) => {
                host.close_stdin();
                let _ = wait_or_kill(&mut host.child, HOST_EXIT_GRACE);
                return Err(e);
            }
        }
    }
    let info = json!({ "id": particle.id, "name": particle.name, "version": particle.version, "dataDir": data_dir_of(particle) });
    let mut relay = Relay {
        particle,
        info,
        host_ids: HashMap::new(),
        backend_ids: HashMap::new(),
        next_host_id: 1,
        next_backend_id: 1,
        windows: 0,
        started: false,
        tray: None,
        events: tx.clone(),
        update: None,
        prompting: false,
        restart: false,
    };
    if let Some(check) = options.update_check.clone() {
        // Ends with the process; a send fails once the relay is gone.
        thread::spawn(move || {
            let mut told = None;
            loop {
                thread::sleep(check.every);
                if let Some(v) = (check.newer)() {
                    if told.as_ref() != Some(&v) {
                        told = Some(v.clone());
                        if tx.send(Input::UpdateReady(v)).is_err() {
                            return;
                        }
                    }
                }
            }
        });
    }
    let mut host_open = true;
    let mut backend_failed = None;
    let mut deadline: Option<Instant> = None;

    loop {
        let input = match deadline {
            Some(d) => match inputs.recv_timeout(d.saturating_duration_since(Instant::now())) {
                Ok(i) => i,
                Err(_) => break,
            },
            // Poll the backend too: a helper process that inherited its pipe
            // would otherwise hide its exit.
            None => match inputs.recv_timeout(Duration::from_millis(250)) {
                Ok(i) => i,
                Err(mpsc::RecvTimeoutError::Timeout) => match backend.as_mut().map(|b| b.child.try_wait()) {
                    Some(Ok(Some(_))) => Input::BackendClosed,
                    _ => continue,
                },
                Err(mpsc::RecvTimeoutError::Disconnected) => Input::HostClosed,
            },
        };
        match input {
            // Already handled: the exit was seen by polling first.
            Input::BackendClosed if backend.is_none() => {}
            Input::HostClosed => {
                host_open = false;
                match backend.as_mut() {
                    Some(b) if deadline.is_none() => {
                        b.close_stdin();
                        deadline = Some(Instant::now() + Duration::from_secs(5));
                    }
                    Some(_) => {}
                    None => break,
                }
            }
            Input::BackendClosed => {
                if let Some(b) = backend.as_mut() {
                    // The channel may have ended on a protocol error while
                    // the backend still runs: close its input and give it a
                    // moment to exit before killing it.
                    b.close_stdin();
                    let status = wait_or_kill(&mut b.child, Duration::from_secs(5)).ok();
                    if let Some(code) = status.and_then(|s| if s.success() { None } else { Some(s.code().unwrap_or(1)) }) {
                        eprintln!("neutron: the backend of {} exited with status {code}", particle.id);
                        backend_failed = Some(code);
                    }
                }
                if host_open {
                    let id = relay.own_host_id();
                    host.send(&Message::Request { id, method: "app.quit".into(), params: json!({}) });
                    host.close_stdin();
                }
                if !host_open {
                    break;
                }
                backend = None;
            }
            Input::Host(m) => {
                if let Err(e) = relay.on_host(m, &mut host, backend.as_mut(), core) {
                    if let Some(mut b) = backend.take() {
                        let _ = b.child.kill();
                        let _ = b.child.wait();
                    }
                    let _ = wait_or_kill(&mut host.child, HOST_EXIT_GRACE);
                    return Err(e);
                }
            }
            Input::Backend(m) => relay.on_backend(m, &mut host, backend.as_mut().expect("backend")),
            Input::Tray(event) => match event.to_message() {
                Some((name, params)) => {
                    if let Some(b) = backend.as_mut() {
                        b.send(&Message::Event { name, params });
                    }
                }
                // The OS asked the launcher to close.
                None => relay.quit(&mut host),
            },
            Input::UpdateReady(version) => {
                relay.update = Some(version.clone());
                match backend.as_mut() {
                    // The backend decides; before app.ready it learns of
                    // the update with app.ready.
                    Some(b) if relay.started => b.send(&Message::Event { name: "app.updateReady".into(), params: json!({ "version": version }) }),
                    Some(_) => {}
                    None => {
                        relay.prompt(None);
                    }
                }
            }
            Input::PromptAnswered { id, restart } => {
                relay.prompting = false;
                if let (Some(id), Some(b)) = (id, backend.as_mut()) {
                    b.send(&Message::Response { id, outcome: Ok(json!({ "restart": restart })) });
                }
                if restart {
                    relay.restart = true;
                    relay.quit(&mut host);
                }
            }
        }
    }
    if let Some(mut b) = backend {
        let _ = b.child.kill();
        let _ = b.child.wait();
    }
    host.close_stdin();
    let status = wait_or_kill(&mut host.child, HOST_EXIT_GRACE).map_err(|e| e.to_string())?;
    let restart = relay.restart;
    if PROTOCOL_ERROR.load(Ordering::Relaxed) {
        return Ok(Exit { code: 1, restart });
    }
    Ok(Exit { code: backend_failed.unwrap_or(status.code().unwrap_or(1)), restart })
}

struct Relay<'a> {
    particle: &'a Particle,
    info: Value,
    /// Host-side request ID -> the backend's ID, for forwarded requests.
    /// `None` marks the launcher's own requests.
    host_ids: HashMap<i64, Option<i64>>,
    /// Backend-side request ID -> the host's ID, for ipc.invoke.
    backend_ids: HashMap<i64, i64>,
    next_host_id: i64,
    next_backend_id: i64,
    windows: usize,
    started: bool,
    /// The particle's tray icon, from `tray.set` until `tray.remove`.
    tray: Option<tray::Tray>,
    /// The launcher's own queue, for events from the tray and the restart
    /// prompt.
    events: Sender<Input>,
    /// The newest update installed while the particle runs.
    update: Option<String>,
    /// The restart prompt is open.
    prompting: bool,
    /// Start the particle again once it quits.
    restart: bool,
}

impl Relay<'_> {
    fn own_host_id(&mut self) -> i64 {
        let id = self.next_host_id;
        self.next_host_id += 1;
        self.host_ids.insert(id, None);
        id
    }

    /// Quits the host; the particle then ends as on `app.quit`.
    fn quit(&mut self, host: &mut Peer) {
        // Before core.hello the host takes no requests; closing its input
        // quits it.
        if self.started {
            let id = self.own_host_id();
            host.send(&Message::Request { id, method: "app.quit".into(), params: json!({}) });
        } else {
            host.close_stdin();
        }
    }

    /// Asks the user, on a thread of its own, whether to restart into the
    /// newest update. Where no dialog can be shown, a notification says the
    /// update opens next time, and the answer is later. Returns false when
    /// there is no update or a prompt is already open.
    fn prompt(&mut self, id: Option<i64>) -> bool {
        let Some(version) = self.update.clone() else { return false };
        if self.prompting {
            return false;
        }
        self.prompting = true;
        let (name, pid, tx) = (self.particle.name.clone(), self.particle.id.clone(), self.events.clone());
        thread::spawn(move || {
            let restart = restart::ask(&name, &version).unwrap_or_else(|| {
                notify_user(&name, &pid, &format!("{name} {version} is ready"), &format!("It opens the next time you start {name}."));
                false
            });
            let _ = tx.send(Input::PromptAnswered { id, restart });
        });
        true
    }

    fn set_tray(&mut self, params: &Value) -> Result<Value, Value> {
        let spec = tray::parse_spec(&self.particle.dir, params)?;
        match &self.tray {
            Some(t) => t.update(spec)?,
            None => {
                let tx = self.events.clone();
                let events = Box::new(move |e| {
                    let _ = tx.send(Input::Tray(e));
                });
                self.tray = Some(tray::Tray::new(&self.particle.id, &self.particle.name, spec, events)?);
            }
        }
        Ok(json!({}))
    }

    fn on_host(&mut self, m: Message, host: &mut Peer, backend: Option<&mut Peer>, core: &InstalledCore) -> Result<(), String> {
        match m {
            Message::Event { name, params } if name == "core.hello" && !self.started => {
                self.started = true;
                if params["protocol"].as_u64() != Some(protocol::VERSION) {
                    host.close_stdin();
                    return Err(format!("core speaks protocol {}, launcher speaks {}", params["protocol"], protocol::VERSION));
                }
                let caps: Vec<&str> = params["capabilities"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
                let missing: Vec<&String> = self.particle.requires.iter().filter(|c| !caps.contains(&c.as_str())).collect();
                if !missing.is_empty() {
                    host.close_stdin();
                    return Err(format!("core {} lacks required capabilities: {missing:?}", core.info.engine));
                }
                let p = self.particle;
                self.info = json!({
                    "id": p.id, "name": p.name, "version": p.version,
                    "dataDir": data_dir_of(p),
                    "engine": params["engine"], "engineVersion": params["engineVersion"], "capabilities": params["capabilities"],
                });
                match backend {
                    Some(b) => {
                        b.send(&Message::Event { name: "app.ready".into(), params: self.info.clone() });
                        if let Some(v) = &self.update {
                            b.send(&Message::Event { name: "app.updateReady".into(), params: json!({ "version": v }) });
                        }
                    }
                    None => {
                        let w = &p.window;
                        let id = self.own_host_id();
                        host.send(&Message::Request {
                            id,
                            method: "window.create".into(),
                            params: json!({
                                "url": w.url.clone().unwrap_or_else(|| "particle://app/".into()),
                                "title": w.title.clone().unwrap_or_else(|| p.name.clone()),
                                "width": w.width.unwrap_or(1024),
                                "height": w.height.unwrap_or(720),
                            }),
                        });
                        self.windows += 1;
                    }
                }
            }
            Message::Event { name, params } => match backend {
                Some(b) => {
                    if matches!(name.as_str(), "ipc.message" | "webview.loaded" | "window.closed" | "menu.clicked") {
                        b.send(&Message::Event { name, params });
                    }
                }
                None if name == "window.closed" => {
                    self.windows = self.windows.saturating_sub(1);
                    if self.windows == 0 {
                        let id = self.own_host_id();
                        host.send(&Message::Request { id, method: "app.quit".into(), params: json!({}) });
                    }
                }
                None => {}
            },
            Message::Request { id, method, params } => match backend {
                Some(b) if method == "ipc.invoke" => {
                    let bid = self.next_backend_id;
                    self.next_backend_id += 1;
                    self.backend_ids.insert(bid, id);
                    b.send(&Message::Request { id: bid, method, params });
                }
                _ => {
                    let channel = params["channel"].as_str().unwrap_or_default().to_owned();
                    host.send(&Message::Response { id, outcome: Err(protocol::error("no_handler", format!("{method}: no handler for channel {channel:?}"))) });
                }
            },
            Message::Response { id, outcome } => {
                if let Some(Some(bid)) = self.host_ids.remove(&id) {
                    if let Some(b) = backend {
                        b.send(&Message::Response { id: bid, outcome });
                    }
                }
            }
        }
        Ok(())
    }

    fn on_backend(&mut self, m: Message, host: &mut Peer, backend: &mut Peer) {
        match m {
            Message::Request { id, method, params } => {
                if FORWARDED.contains(&method.as_str()) {
                    if !self.started {
                        backend.send(&Message::Response { id, outcome: Err(protocol::error("denied", "wait for app.ready")) });
                        return;
                    }
                    let hid = self.next_host_id;
                    self.next_host_id += 1;
                    self.host_ids.insert(hid, Some(id));
                    host.send(&Message::Request { id: hid, method, params });
                    return;
                }
                let outcome = match method.as_str() {
                    "app.info" => Ok(self.info.clone()),
                    "app.quit" => {
                        self.quit(host);
                        Ok(json!({}))
                    }
                    "app.restart" => {
                        self.restart = true;
                        self.quit(host);
                        Ok(json!({}))
                    }
                    // Answered when the user answers.
                    "app.promptRestart" if self.prompt(Some(id)) => return,
                    "app.promptRestart" if self.update.is_none() => Err(protocol::error("denied", "no update is ready")),
                    "app.promptRestart" => Err(protocol::error("denied", "the restart prompt is already open")),
                    "shell.openExternal" => open_external(params["url"].as_str().unwrap_or_default()),
                    "clipboard.readText" => clipboard(|c| c.get_text()).map(|text| json!({ "text": text })),
                    "clipboard.writeText" => {
                        let text = params["text"].as_str().unwrap_or_default().to_owned();
                        clipboard(move |c| c.set_text(text)).map(|_| json!({}))
                    }
                    "notification.show" => notify(&self.particle.name, &self.particle.id, &params),
                    "tray.set" => self.set_tray(&params),
                    "tray.remove" => {
                        self.tray = None;
                        Ok(json!({}))
                    }
                    _ => Err(protocol::error("unknown_method", method.clone())),
                };
                backend.send(&Message::Response { id, outcome });
            }
            Message::Response { id, outcome } => {
                if let Some(hid) = self.backend_ids.remove(&id) {
                    host.send(&Message::Response { id: hid, outcome });
                }
            }
            // The backend sends no events in version 1.
            Message::Event { .. } => {}
        }
    }
}

/// Waits for a child, killing it if it has not exited within `grace`.
fn wait_or_kill(child: &mut Child, grace: Duration) -> std::io::Result<std::process::ExitStatus> {
    let end = Instant::now() + grace;
    while Instant::now() < end {
        if let Some(status) = child.try_wait()? {
            return Ok(status);
        }
        thread::sleep(Duration::from_millis(50));
    }
    eprintln!("neutron: the core host did not exit within {}s; killing it", grace.as_secs());
    let _ = child.kill();
    child.wait()
}

/// Checks a URL for shell.openExternal. The SDK sends `new URL(url).href`, so
/// a valid URL here is already percent-encoded: only printable ASCII without
/// spaces, quotes, or angle brackets. That also means no OS quoting can
/// change it on the way to the opener.
fn external_url_ok(url: &str) -> bool {
    let printable = url.bytes().all(|b| b.is_ascii_graphic() && !b"\"<>\\^`{|}".contains(&b));
    if !printable || url.len() > 8192 {
        return false;
    }
    let lower = url.to_ascii_lowercase();
    for prefix in ["https://", "http://"] {
        if let Some(rest) = lower.strip_prefix(prefix) {
            // A host is required, and it must not hide userinfo tricks.
            let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
            return !authority.is_empty() && !authority.contains('@');
        }
    }
    if let Some(rest) = lower.strip_prefix("mailto:") {
        // Only the RFC 6068 fields a mail client fills in; no attach= or
        // other client-specific parameters.
        let query = rest.split_once('?').map(|(_, q)| q).unwrap_or("");
        return query.is_empty()
            || query.split('&').all(|field| {
                let name = field.split('=').next().unwrap_or("");
                matches!(name, "to" | "cc" | "bcc" | "subject" | "body")
            });
    }
    false
}

fn open_external(url: &str) -> Result<Value, Value> {
    if !external_url_ok(url) {
        return Err(protocol::error(
            "denied",
            "only well-formed http, https, and mailto URLs open externally",
        ));
    }
    // Pass the URL as one argument; no shell is involved.
    let mut cmd = if cfg!(target_os = "macos") {
        Command::new("open")
    } else if cfg!(windows) {
        Command::new("rundll32")
    } else {
        Command::new("xdg-open")
    };
    #[cfg(windows)]
    {
        // rundll32 hands its raw command-line tail to the handler, so add the
        // URL verbatim instead of with C runtime quoting.
        use std::os::windows::process::CommandExt;
        cmd.raw_arg("url.dll,FileProtocolHandler").raw_arg(url);
    }
    #[cfg(not(windows))]
    cmd.arg(url);
    cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    match cmd.spawn() {
        Ok(mut child) => {
            thread::spawn(move || child.wait());
            Ok(json!({}))
        }
        Err(e) => Err(protocol::error("internal", e.to_string())),
    }
}

/// Shows a desktop notification outside the core protocol, such as the
/// launcher's own progress and errors; failures are ignored.
/// `bundle_id` is the app's bundle ID on macOS.
pub fn notify_user(app_name: &str, bundle_id: &str, title: &str, body: &str) {
    let _ = notify(app_name, bundle_id, &json!({ "title": title, "body": body }));
}

fn notify(app_name: &str, bundle_id: &str, params: &Value) -> Result<Value, Value> {
    let title = params["title"].as_str().unwrap_or_default();
    if title.is_empty() {
        return Err(protocol::error("bad_params", "title is required"));
    }
    // Without an application set, notify-rust looks one up with an
    // AppleScript query for an app named "use_default", which opens a
    // "Where is use_default?" dialog and blocks until someone answers it.
    // The particle's bundle ID names its runtime bundle (mac_bundle.rs); if
    // macOS does not know it, notifications are dropped rather than hang.
    #[cfg(not(target_os = "macos"))]
    let _ = bundle_id;
    #[cfg(target_os = "macos")]
    {
        static SET: std::sync::Once = std::sync::Once::new();
        SET.call_once(|| {
            let _ = notify_rust::set_application(bundle_id);
        });
    }
    notify_rust::Notification::new()
        .appname(app_name)
        .summary(title)
        .body(params["body"].as_str().unwrap_or_default())
        .show()
        .map(|_| json!({}))
        .map_err(|e| protocol::error("unsupported", e.to_string()))
}

fn clipboard<T>(f: impl FnOnce(&mut arboard::Clipboard) -> Result<T, arboard::Error>) -> Result<T, Value> {
    let mut c = arboard::Clipboard::new().map_err(|e| protocol::error("unsupported", e.to_string()))?;
    f(&mut c).map_err(|e| protocol::error("internal", e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::external_url_ok;

    #[test]
    fn external_urls() {
        for ok in [
            "https://example.com",
            "https://example.com/a%20b?q=%22x%22#top",
            "HTTP://example.com:8080/",
            "mailto:a@example.com",
            "mailto:a@example.com?subject=Hi&body=Hello%20there",
        ] {
            assert!(external_url_ok(ok), "{ok}");
        }
        for bad in [
            "file:///etc/passwd",
            "javascript:alert(1)",
            "https:example.com",
            "https://",
            "https://a b.com",
            "https://example.com/\"onload",
            "https://user@evil.com",
            "mailto:a@example.com?attach=/etc/passwd",
            "mailto:a@example.com?subject=x&attach=y",
            "https://\u{e9}xample.com",
            "https://example.com/\n",
        ] {
            assert!(!external_url_ok(bad), "{bad}");
        }
    }
}
