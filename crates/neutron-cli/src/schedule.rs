//! Runs `neutron update --scheduled` every few hours as the current user,
//! so the cores apps installed stay patched without anyone running it:
//!
//! - Linux: a systemd user timer (`neutron-update.timer`).
//! - macOS: a LaunchAgent (`dev.neutron.update`), logging to
//!   `~/Library/Logs/Neutron/update.log`.
//! - Windows: a Task Scheduler task (`Neutron Update`).
//!
//! An app started from a package calls [`ensure`], which sets this up once
//! the store holds cores from app channels, and again only when the
//! scheduled executable has gone (such as when the app it was in was
//! uninstalled). `neutron schedule remove` turns it off for good.

use neutron_manager::Store;
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

pub const INTERVAL_HOURS: u32 = 6;

/// The executable a schedule runs: the AppImage file when running from
/// one, whose mounted path goes away, else this executable.
pub fn this_exe() -> Result<PathBuf, String> {
    if let Some(p) = std::env::var_os("APPIMAGE") {
        return Ok(PathBuf::from(p));
    }
    std::env::current_exe().map_err(|e| e.to_string())
}

/// What was last scheduled: `{ "exe": path }`, or `{ "disabled": true }`
/// after `neutron schedule remove`.
fn marker() -> Option<PathBuf> {
    neutron_manager::user_root().map(|r| r.join(".neutron-update").join("schedule.json"))
}

fn write_marker(value: Value) -> Result<(), String> {
    let path = marker().ok_or("no per-user core store")?;
    fs::create_dir_all(path.parent().unwrap()).map_err(|e| e.to_string())?;
    fs::write(&path, value.to_string()).map_err(|e| format!("{}: {e}", path.display()))
}

pub fn install(exe: &Path) -> Result<(), String> {
    if exe.to_str().is_none_or(|s| s.contains(['\n', '\r'])) {
        return Err(format!("{}: cannot schedule this path", exe.display()));
    }
    imp::install(exe)?;
    write_marker(json!({ "exe": exe }))
}

pub fn remove() -> Result<(), String> {
    imp::remove()?;
    write_marker(json!({ "disabled": true }))
}

pub fn status() -> Result<String, String> {
    imp::status()
}

/// On an app's start: schedules updates if the store holds cores from app
/// channels and they are not scheduled with an executable that still
/// exists. Failures are printed, never fatal. Skipped with `NEUTRON_CORES`,
/// a store the scheduled run would not see.
pub fn ensure(store: &Store) {
    if std::env::var_os("NEUTRON_CORES").is_some() || neutron_update::sources_in_use(&store.list()).is_empty() {
        return;
    }
    let Some(path) = marker() else { return };
    let recorded: Value = fs::read(&path).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
    if recorded["disabled"] == true || recorded["exe"].as_str().is_some_and(|e| Path::new(e).is_file()) {
        return;
    }
    match this_exe().and_then(|exe| install(&exe)) {
        Ok(()) => eprintln!("neutron: scheduled core updates every {INTERVAL_HOURS} hours"),
        Err(e) => eprintln!("neutron: scheduling core updates: {e}"),
    }
}

fn run(cmd: &mut Command) -> Result<String, String> {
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

    /// One ExecStart word: quoted, with systemd's specifiers and variables
    /// escaped.
    pub(super) fn exec_word(s: &str) -> String {
        format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\"").replace('%', "%%").replace('$', "$$"))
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
        let _ = systemctl(&["disable", "--now", &format!("{UNIT}.timer")]);
        let dir = unit_dir()?;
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
        let _ = run(Command::new("launchctl").args(["bootout", &format!("{}/{LABEL}", domain()?)]));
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

    const TASK: &str = "Neutron Update";

    /// A task for the current user, run while they are logged on: every
    /// few hours, as soon as possible after a missed run, on battery too.
    pub(super) fn task_xml(exe: &Path) -> String {
        format!(
            r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo><Description>Keeps the Neutron cores apps installed up to date.</Description></RegistrationInfo>
  <Triggers>
    <TimeTrigger>
      <Repetition><Interval>PT{INTERVAL_HOURS}H</Interval><StopAtDurationEnd>false</StopAtDurationEnd></Repetition>
      <StartBoundary>2026-01-01T00:00:00</StartBoundary>
      <Enabled>true</Enabled>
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
    <Exec><Command>{exe}</Command><Arguments>update --scheduled</Arguments></Exec>
  </Actions>
</Task>
"#,
            exe = xml(&exe.to_string_lossy()),
        )
    }

    pub fn install(exe: &Path) -> Result<(), String> {
        // schtasks reads task XML as UTF-16.
        let mut bytes = vec![0xff, 0xfe];
        bytes.extend(task_xml(exe).encode_utf16().flat_map(u16::to_le_bytes));
        let file = tempfile_path();
        std::fs::write(&file, bytes).map_err(|e| e.to_string())?;
        let made = run(Command::new("schtasks").args(["/Create", "/F", "/TN", TASK, "/XML"]).arg(&file));
        let _ = std::fs::remove_file(&file);
        made.map(|_| ())
    }

    fn tempfile_path() -> std::path::PathBuf {
        std::env::temp_dir().join(format!("neutron-update-task-{}.xml", std::process::id()))
    }

    pub fn remove() -> Result<(), String> {
        let _ = run(Command::new("schtasks").args(["/Delete", "/F", "/TN", TASK]));
        Ok(())
    }

    pub fn status() -> Result<String, String> {
        run(Command::new("schtasks").args(["/Query", "/TN", TASK, "/V", "/FO", "LIST"]))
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
    fn systemd_units_quote_the_executable() {
        assert_eq!(exec_word(r#"/opt/My App/50% "x"/$HOME\n"#), r#""/opt/My App/50%% \"x\"/$$HOME\\n""#);
        let (service, timer) = units(Path::new("/home/a b/Hello.AppImage"));
        assert!(service.contains("ExecStart=\"/home/a b/Hello.AppImage\" update --scheduled\n"), "{service}");
        assert!(timer.contains("Persistent=true") && timer.contains("WantedBy=timers.target"), "{timer}");
    }
}
