//! Runs `neutron update --scheduled` every few hours as the current user,
//! so the cores apps installed stay patched without anyone running it:
//!
//! - Linux: a systemd user timer (`neutron-update.timer`).
//! - macOS: a LaunchAgent (`dev.neutron.update`), logging to
//!   `~/Library/Logs/Neutron/update.log`.
//! - Windows: a Task Scheduler task (`Neutron Update (<user>)`).
//!
//! An app started from a package calls [`ensure`], which sets this up once
//! the store holds cores from app channels, and again only when the
//! scheduled executable has gone (such as when the app it was in was
//! uninstalled). `neutron schedule remove` turns it off for good.
//!
//! The scheduled run sees the default store, so nothing here works on a
//! store set by `NEUTRON_CORES`.

use neutron_manager::Store;
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

pub const INTERVAL_HOURS: u32 = 6;

/// The executable a schedule runs: the AppImage file when running from
/// one, whose mounted path goes away, else this executable. `APPIMAGE` is
/// trusted only when this executable is inside the AppImage's mount
/// (`APPDIR`), since a terminal started from another AppImage passes its
/// `APPIMAGE` on.
pub fn this_exe() -> Result<PathBuf, String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    // An MSIX app runs its stable alias; a package built before aliases has
    // none, and runs its versioned path.
    #[cfg(windows)]
    if let Some(alias) = std::env::var_os("LOCALAPPDATA").and_then(|l| msix_alias(&exe, Path::new(&l))).filter(|a| present(a)) {
        return Ok(alias);
    }
    if let (Some(image), Some(dir)) = (std::env::var_os("APPIMAGE"), std::env::var_os("APPDIR")) {
        if !dir.is_empty() && exe.starts_with(&dir) {
            return Ok(PathBuf::from(image));
        }
    }
    Ok(exe)
}

/// The app execution alias of an MSIX app's executable, which `neutron
/// build` names after the package identity. The executable itself lives in
/// `...\WindowsApps\<identity>_<version>_<arch>__<publisher id>`, which
/// each app update replaces, while the alias in
/// `%LOCALAPPDATA%\Microsoft\WindowsApps` stays. None outside a package.
#[cfg_attr(not(windows), allow(dead_code))]
fn msix_alias(exe: &Path, local_app_data: &Path) -> Option<PathBuf> {
    let package_dir = exe.parent()?;
    if !package_dir.parent()?.file_name()?.to_str()?.eq_ignore_ascii_case("WindowsApps") {
        return None;
    }
    let identity = package_dir.file_name()?.to_str()?.split_once('_')?.0;
    Some(local_app_data.join("Microsoft").join("WindowsApps").join(format!("{identity}.exe")))
}

/// Whether a file is there. An app execution alias is a reparse point that
/// only process creation follows, so it is not followed here.
fn present(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| !m.is_dir())
}

/// Refuses to work on a store set by `NEUTRON_CORES`, which the scheduled
/// run would not see.
pub fn check_default_store() -> Result<(), String> {
    if std::env::var_os("NEUTRON_CORES").is_some() {
        return Err("the schedule updates the default core store; unset NEUTRON_CORES".into());
    }
    Ok(())
}

/// `<per-user store>/.neutron-update`, where the schedule's state lives.
fn state_dir() -> Option<PathBuf> {
    neutron_manager::user_root().map(|r| r.join(".neutron-update"))
}

/// What was last scheduled: `{ "exe": path, "channel": {...} }`, or
/// `{ "disabled": true }` after `neutron schedule remove`. Null when there
/// is no such file; an error when it exists but cannot be read, so a
/// damaged file is never taken as "never scheduled".
fn read_marker() -> Result<Value, String> {
    let Some(path) = state_dir().map(|d| d.join("schedule.json")) else { return Ok(Value::Null) };
    match fs::read(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|e| format!("{}: {e}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Value::Null),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

/// Writes `name` in the state directory through a temporary file, so a
/// reader never sees it half written.
fn write_state(name: &str, value: &Value) -> Result<(), String> {
    let dir = state_dir().ok_or("no per-user core store")?;
    fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let tmp = dir.join(format!(".{name}.{}.tmp", std::process::id()));
    fs::write(&tmp, value.to_string()).map_err(|e| format!("{}: {e}", tmp.display()))?;
    fs::rename(&tmp, dir.join(name)).map_err(|e| format!("{}: {e}", dir.display()))
}

/// Runs `f` holding the schedule's lock, so two apps starting at once do not
/// leave the scheduler and `schedule.json` naming different executables.
fn locked<T>(f: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
    let dir = state_dir().ok_or("no per-user core store")?;
    fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let lock = fs::File::create(dir.join("schedule.lock")).map_err(|e| e.to_string())?;
    lock.lock().map_err(|e| e.to_string())?;
    f()
}

/// The user's own release channel, which the scheduled run updates from
/// as `neutron update` would with `NEUTRON_UPDATE_URL` and
/// `NEUTRON_UPDATE_KEYS` set. `schedule install` saves it from the
/// environment, since a scheduled run has none of the user's.
pub struct UserChannel {
    pub url: String,
    pub keys: Vec<String>,
    pub name: String,
    /// The store root to install into: the per-user store unless given,
    /// since the schedule runs without administrator rights.
    pub root: PathBuf,
    /// `NEUTRON_UPDATE_ALLOW_FILE=1` was set.
    pub allow_file: bool,
}

impl UserChannel {
    /// From `NEUTRON_UPDATE_URL` and `NEUTRON_UPDATE_KEYS`; None when the
    /// URL is not set. Checked as `neutron update` checks them; the root
    /// must be one of the default store's roots.
    pub fn from_env(name: String, root: Option<PathBuf>) -> Result<Option<UserChannel>, String> {
        let Some(url) = crate::update::env_url() else { return Ok(None) };
        let keys: Vec<String> = std::env::var("NEUTRON_UPDATE_KEYS").unwrap_or_default().split(',').map(|k| k.trim().to_owned()).filter(|k| !k.is_empty()).collect();
        crate::update::Source::new(url.clone(), keys.iter().map(String::as_str), "NEUTRON_UPDATE_KEYS")?;
        if !neutron_manager::valid_engine(&name) {
            return Err(format!("bad channel name {name:?}"));
        }
        let root = match root {
            Some(r) => std::path::absolute(&r).map_err(|e| format!("{}: {e}", r.display()))?,
            None => neutron_manager::user_root().ok_or("no per-user core store")?,
        };
        let roots = neutron_manager::default_roots();
        if !roots.contains(&root) {
            let list: Vec<String> = roots.iter().map(|r| r.display().to_string()).collect();
            return Err(format!("{} is not a core store; use one of: {}", root.display(), list.join(", ")));
        }
        let allow_file = std::env::var_os("NEUTRON_UPDATE_ALLOW_FILE").is_some_and(|v| v == "1");
        Ok(Some(UserChannel { url, keys, name, root, allow_file }))
    }

    fn to_json(&self) -> Value {
        json!({ "url": self.url, "keys": self.keys, "name": self.name, "root": self.root, "allowFile": self.allow_file })
    }

    fn of_json(v: &Value) -> Result<UserChannel, String> {
        let text = |k: &str| v[k].as_str().map(str::to_owned).ok_or(format!("schedule.json: channel has no {k}"));
        Ok(UserChannel {
            url: text("url")?,
            keys: v["keys"].as_array().into_iter().flatten().filter_map(|k| k.as_str().map(str::to_owned)).collect(),
            name: text("name")?,
            root: PathBuf::from(text("root")?),
            allow_file: v["allowFile"] == true,
        })
    }
}

/// The user's channel saved by `schedule install`, if any. An error when
/// `schedule.json` is damaged, so the run reports it instead of quietly
/// skipping the user's channel.
pub fn saved_channel() -> Option<Result<UserChannel, String>> {
    match read_marker() {
        Ok(marker) => marker.get("channel").filter(|c| !c.is_null()).map(UserChannel::of_json),
        Err(e) => Some(Err(e)),
    }
}

/// Schedules `exe`, an absolute path to an existing file. With a channel,
/// the scheduled run also updates from it; without one, a channel saved
/// before is kept, so an app rescheduling with its own executable keeps
/// the user's channel.
pub fn install(exe: &Path, channel: Option<&UserChannel>) -> Result<(), String> {
    locked(|| install_locked(exe, channel))
}

fn install_locked(exe: &Path, channel: Option<&UserChannel>) -> Result<(), String> {
    if !exe.is_absolute() || !present(exe) || exe.to_str().is_none_or(|s| s.contains(['\n', '\r'])) {
        return Err(format!("{}: cannot schedule this path; it must be an absolute path to an executable", exe.display()));
    }
    let channel = match channel {
        Some(c) => c.to_json(),
        // A damaged schedule.json has no channel to keep.
        None => read_marker().ok().and_then(|m| m.get("channel").cloned()).unwrap_or(Value::Null),
    };
    imp::install(exe)?;
    write_state("schedule.json", &json!({ "exe": exe, "channel": channel }))
}

/// Removes the schedule and forgets the saved channel. Fails, recording
/// nothing, when the scheduler could not remove an existing schedule.
pub fn remove() -> Result<(), String> {
    locked(|| {
        imp::remove()?;
        write_state("schedule.json", &json!({ "disabled": true }))
    })
}

/// Records how a scheduled run ended, for `schedule status`.
pub fn record_run(result: &Result<i32, String>) {
    let value = match result {
        Ok(code) => json!({ "time": neutron_update::unix_now(), "code": code }),
        Err(e) => json!({ "time": neutron_update::unix_now(), "code": 1, "error": e }),
    };
    if let Err(e) = write_state("last-run.json", &value) {
        eprintln!("neutron: recording the run: {e}");
    }
}

pub fn status() -> Result<String, String> {
    let marker = read_marker();
    if marker.as_ref().is_ok_and(|m| m["disabled"] == true) {
        return Ok("not scheduled: turned off with `neutron schedule remove`\n".into());
    }
    let mut text = imp::status()?;
    match saved_channel() {
        Some(Ok(c)) => {
            text += &format!("\nyour channel: {} at {} into {}\n", c.name, c.url, c.root.display());
            text += &format!("trusted keys: {}\n", c.keys.join(", "));
            if c.allow_file {
                text += "file:// URLs allowed\n";
            }
        }
        Some(Err(e)) => text += &format!("\nyour channel: {e}\n"),
        None => text += "\nyour channel: none (only apps' channels are updated)\n",
    }
    let last = state_dir().and_then(|d| fs::read(d.join("last-run.json")).ok()).and_then(|b| serde_json::from_slice::<Value>(&b).ok());
    match last {
        Some(run) => {
            let ago = neutron_update::unix_now().saturating_sub(run["time"].as_u64().unwrap_or(0)) / 60;
            let outcome = match (run["code"].as_i64(), run["error"].as_str()) {
                (_, Some(e)) => format!("failed: {e}"),
                (Some(0), None) => "succeeded".into(),
                _ => "had failures; see the log".into(),
            };
            text += &format!("last run: {ago} minutes ago, {outcome}\n");
        }
        None => text += "last run: none yet\n",
    }
    Ok(text)
}

/// On an app's start: schedules updates if the store holds cores from app
/// channels or a packaged particle is registered for updates
/// (selfupdate.rs), and they are not scheduled with an executable that still
/// exists. Failures are printed, never fatal. Skipped with `NEUTRON_CORES`,
/// a store the scheduled run would not see, and when `schedule.json` is
/// damaged, which might hide a `schedule remove`.
pub fn ensure(store: &Store) {
    let apps = !neutron_update::sources_in_use(&store.list()).is_empty() || !neutron_update::registered_particles(&neutron_launcher::particle::data_dir()).is_empty();
    // A store or data directory from the environment is not what the
    // scheduled run sees.
    if check_default_store().is_err() || std::env::var_os("NEUTRON_DATA").is_some() || state_dir().is_none() || !apps {
        return;
    }
    let scheduled = locked(|| {
        let recorded = read_marker()?;
        if recorded["disabled"] == true || recorded["exe"].as_str().is_some_and(|e| present(Path::new(e))) {
            return Ok(false);
        }
        install_locked(&this_exe()?, None).map(|()| true)
    });
    match scheduled {
        Ok(true) => eprintln!("neutron: scheduled updates every {INTERVAL_HOURS} hours"),
        Ok(false) => {}
        Err(e) => eprintln!("neutron: scheduling core updates: {e}"),
    }
}

fn run(cmd: &mut Command) -> Result<String, String> {
    // A GUI app must not flash a console window for each scheduler call.
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(cmd, 0x0800_0000); // CREATE_NO_WINDOW
    let name = cmd.get_program().to_string_lossy().into_owned();
    let out = cmd.output().map_err(|e| format!("{name}: {e}"))?;
    let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    if out.status.success() { Ok(text) } else { Err(format!("{name} failed: {}", text.trim())) }
}

#[cfg_attr(target_os = "linux", allow(dead_code))]
fn xml(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

#[cfg(target_os = "linux")]
mod imp {
    use super::{run, INTERVAL_HOURS};
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::process::Command;

    const UNIT: &str = "neutron-update";

    fn unit_dir() -> Result<PathBuf, String> {
        let config = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
            .ok_or("no home directory")?;
        Ok(config.join("systemd").join("user"))
    }

    /// The ExecStart executable: quoted, with systemd's specifiers escaped.
    /// systemd expands `$` only in arguments, so it stays as it is here.
    pub(super) fn exec_word(s: &str) -> String {
        format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\"").replace('%', "%%"))
    }

    pub(super) fn units(exe: &Path) -> (String, String) {
        let service = format!(
            "[Unit]\nDescription=Update Neutron cores\n\n[Service]\nType=oneshot\nExecStart={} update --scheduled\nNice=10\n",
            exec_word(&exe.to_string_lossy())
        );
        let timer = format!(
            "[Unit]\nDescription=Update Neutron cores every {INTERVAL_HOURS} hours\n\n[Timer]\nOnCalendar=*-*-* 00/{INTERVAL_HOURS}:00:00\nRandomizedDelaySec=1h\nPersistent=true\n\n[Install]\nWantedBy=timers.target\n"
        );
        (service, timer)
    }

    fn systemctl(args: &[&str]) -> Result<String, String> {
        run(Command::new("systemctl").arg("--user").args(args))
    }

    pub fn install(exe: &Path) -> Result<(), String> {
        let dir = unit_dir()?;
        fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        let (service, timer) = units(exe);
        fs::write(dir.join(format!("{UNIT}.service")), service).map_err(|e| e.to_string())?;
        fs::write(dir.join(format!("{UNIT}.timer")), timer).map_err(|e| e.to_string())?;
        systemctl(&["daemon-reload"])?;
        systemctl(&["enable", "--now", &format!("{UNIT}.timer")]).map(|_| ())
    }

    pub fn remove() -> Result<(), String> {
        let dir = unit_dir()?;
        if dir.join(format!("{UNIT}.timer")).exists() {
            systemctl(&["disable", "--now", &format!("{UNIT}.timer")])?;
        }
        for ext in ["timer", "service"] {
            let _ = fs::remove_file(dir.join(format!("{UNIT}.{ext}")));
        }
        let _ = systemctl(&["daemon-reload"]);
        Ok(())
    }

    pub fn status() -> Result<String, String> {
        systemctl(&["list-timers", "--all", "--no-pager", &format!("{UNIT}.timer")])
    }
}

#[cfg(target_os = "macos")]
mod imp {
    use super::{run, xml, INTERVAL_HOURS};
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::process::Command;

    const LABEL: &str = "dev.neutron.update";

    fn home() -> Result<PathBuf, String> {
        std::env::var_os("HOME").map(PathBuf::from).ok_or_else(|| "no home directory".into())
    }

    fn plist_path() -> Result<PathBuf, String> {
        Ok(home()?.join("Library/LaunchAgents").join(format!("{LABEL}.plist")))
    }

    fn domain() -> Result<String, String> {
        Ok(format!("gui/{}", run(Command::new("id").arg("-u"))?.trim()))
    }

    pub fn install(exe: &Path) -> Result<(), String> {
        let logs = home()?.join("Library/Logs/Neutron");
        fs::create_dir_all(&logs).map_err(|e| e.to_string())?;
        let log = xml(&logs.join("update.log").to_string_lossy());
        let plist = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>{LABEL}</string>
  <key>ProgramArguments</key>
  <array><string>{exe}</string><string>update</string><string>--scheduled</string></array>
  <key>StartInterval</key><integer>{interval}</integer>
  <key>RunAtLoad</key><true/>
  <key>ProcessType</key><string>Background</string>
  <key>LowPriorityIO</key><true/>
  <key>StandardOutPath</key><string>{log}</string>
  <key>StandardErrorPath</key><string>{log}</string>
</dict>
</plist>
"#,
            exe = xml(&exe.to_string_lossy()),
            interval = INTERVAL_HOURS * 60 * 60,
        );
        let path = plist_path()?;
        fs::create_dir_all(path.parent().unwrap()).map_err(|e| e.to_string())?;
        fs::write(&path, plist).map_err(|e| format!("{}: {e}", path.display()))?;
        let domain = domain()?;
        // Replace a loaded copy, which may name another executable.
        let _ = run(Command::new("launchctl").args(["bootout", &format!("{domain}/{LABEL}")]));
        run(Command::new("launchctl").args(["bootstrap", &domain]).arg(&path)).map(|_| ())
    }

    pub fn remove() -> Result<(), String> {
        let job = format!("{}/{LABEL}", domain()?);
        if run(Command::new("launchctl").args(["print", &job])).is_ok() {
            run(Command::new("launchctl").args(["bootout", &job]))?;
        }
        let _ = fs::remove_file(plist_path()?);
        Ok(())
    }

    pub fn status() -> Result<String, String> {
        run(Command::new("launchctl").args(["print", &format!("{}/{LABEL}", domain()?)]))
    }
}

#[cfg(windows)]
mod imp {
    use super::{run, xml, INTERVAL_HOURS};
    use std::path::Path;
    use std::process::Command;

    /// Tasks in the root folder are shared by every user of the machine,
    /// so each user's task carries their name.
    pub(super) fn task_name() -> String {
        let part = |v: &str| std::env::var(v).unwrap_or_default().chars().filter(|c| !"\\/:*?\"<>|".contains(*c)).collect::<String>();
        let (domain, user) = (part("USERDOMAIN"), part("USERNAME"));
        match (domain.is_empty(), user.is_empty()) {
            (_, true) => "Neutron Update".into(),
            (true, false) => format!("Neutron Update ({user})"),
            (false, false) => format!("Neutron Update ({domain}-{user})"),
        }
    }

    /// What the task runs. A console program, such as the `neutron.exe`
    /// command, would open a console window on each run, so it runs inside
    /// a headless console host instead; a GUI program, such as a packaged
    /// app's launcher, runs as it is.
    pub(super) fn action(exe: &Path) -> Result<(String, String), String> {
        let args = "update --scheduled";
        // An app execution alias cannot be read; it starts a packaged app's
        // GUI launcher.
        let console = std::fs::read(exe).is_ok_and(|bytes| crate::build::is_console_program(&bytes));
        if !console {
            return Ok((exe.to_string_lossy().into_owned(), args.into()));
        }
        let windows = std::env::var_os("SystemRoot").ok_or("SystemRoot is not set")?;
        let conhost = Path::new(&windows).join("System32").join("conhost.exe");
        // Windows paths cannot contain quotes, so quoting the path is enough.
        Ok((conhost.to_string_lossy().into_owned(), format!("--headless \"{}\" {args}", exe.display())))
    }

    /// A task for the current user, run while they are logged on: every
    /// few hours, as soon as possible after a missed run, on battery too.
    pub(super) fn task_xml(command: &str, arguments: &str) -> String {
        format!(
            r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo><Description>Keeps the Neutron cores apps installed up to date.</Description></RegistrationInfo>
  <Triggers>
    <TimeTrigger>
      <Repetition><Interval>PT{INTERVAL_HOURS}H</Interval><StopAtDurationEnd>false</StopAtDurationEnd></Repetition>
      <StartBoundary>2026-01-01T00:00:00</StartBoundary>
      <Enabled>true</Enabled>
      <RandomDelay>PT1H</RandomDelay>
    </TimeTrigger>
  </Triggers>
  <Settings>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <StartWhenAvailable>true</StartWhenAvailable>
    <RunOnlyIfNetworkAvailable>true</RunOnlyIfNetworkAvailable>
    <ExecutionTimeLimit>PT2H</ExecutionTimeLimit>
    <Enabled>true</Enabled>
  </Settings>
  <Actions Context="Author">
    <Exec><Command>{command}</Command><Arguments>{arguments}</Arguments></Exec>
  </Actions>
</Task>
"#,
            command = xml(command),
            arguments = xml(arguments),
        )
    }

    pub fn install(exe: &Path) -> Result<(), String> {
        // schtasks reads task XML as UTF-16.
        let mut bytes = vec![0xff, 0xfe];
        let (command, arguments) = action(exe)?;
        bytes.extend(task_xml(&command, &arguments).encode_utf16().flat_map(u16::to_le_bytes));
        let file = tempfile_path();
        std::fs::write(&file, bytes).map_err(|e| e.to_string())?;
        let made = run(Command::new("schtasks").args(["/Create", "/F", "/TN", &task_name(), "/XML"]).arg(&file));
        let _ = std::fs::remove_file(&file);
        made.map(|_| ())
    }

    fn tempfile_path() -> std::path::PathBuf {
        std::env::temp_dir().join(format!("neutron-update-task-{}.xml", std::process::id()))
    }

    pub fn remove() -> Result<(), String> {
        let task = task_name();
        if run(Command::new("schtasks").args(["/Query", "/TN", &task])).is_ok() {
            run(Command::new("schtasks").args(["/Delete", "/F", "/TN", &task]))?;
        }
        Ok(())
    }

    pub fn status() -> Result<String, String> {
        run(Command::new("schtasks").args(["/Query", "/TN", &task_name(), "/V", "/FO", "LIST"]))
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
mod imp {
    use std::path::Path;
    pub fn install(_exe: &Path) -> Result<(), String> {
        Err("scheduling updates is not supported on this OS".into())
    }
    pub fn remove() -> Result<(), String> {
        Ok(())
    }
    pub fn status() -> Result<String, String> {
        Err("scheduling updates is not supported on this OS".into())
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::imp::{exec_word, units};
    use std::path::Path;

    #[test]
    fn msix_apps_schedule_their_alias() {
        let local = Path::new("/u/AppData/Local");
        let exe = Path::new("/p/WindowsApps/dev.neutron.examples.hello_0.1.0.0_x64__8wekyb3d8bbwe/Hello.exe");
        assert_eq!(super::msix_alias(exe, local).unwrap(), local.join("Microsoft/WindowsApps/dev.neutron.examples.hello.exe"));
        assert_eq!(super::msix_alias(Path::new("/u/AppData/Local/Programs/Hello/Hello.exe"), local), None);
    }

    #[test]
    fn systemd_units_quote_the_executable() {
        assert_eq!(exec_word(r#"/opt/My App/50% "x"/$HOME\n"#), r#""/opt/My App/50%% \"x\"/$HOME\\n""#);
        let (service, timer) = units(Path::new("/home/a b/Hello.AppImage"));
        assert!(service.contains("ExecStart=\"/home/a b/Hello.AppImage\" update --scheduled\n"), "{service}");
        assert!(timer.contains("Persistent=true") && timer.contains("WantedBy=timers.target"), "{timer}");
    }
}
