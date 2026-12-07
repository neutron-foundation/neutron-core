//! Asks the user whether to restart a particle into an update that was
//! installed while it ran: a native Restart/Later dialog.
//!
//! - Linux: `zenity --question`, when a display and zenity are present.
//! - macOS: `osascript`'s `display dialog`.
//! - Windows: a message box with Yes and No.
//!
//! The dialog blocks, so callers run it on a thread of its own.


/// Shows the dialog and waits for the answer: `Some(true)` to restart now,
/// `Some(false)` for later, `None` when no dialog could be shown.
pub fn ask(app_name: &str, version: &str) -> Option<bool> {
    let title = format!("{app_name} update");
    let text = format!("{app_name} {version} is ready. Restart {app_name} now to use it?");
    imp::ask(&title, &text)
}

#[cfg(target_os = "linux")]
mod imp {
    use std::process::Command;

    pub fn ask(title: &str, text: &str) -> Option<bool> {
        let display = std::env::var_os("DISPLAY").is_some() || std::env::var_os("WAYLAND_DISPLAY").is_some();
        if !display {
            return None;
        }
        let status = Command::new("zenity")
            .args(["--question", "--title", title, "--text", text, "--ok-label", "Restart", "--cancel-label", "Later", "--no-markup"])
            .status()
            .ok()?;
        // 0: Restart; 1: Later or closed; anything else is zenity failing.
        match status.code() {
            Some(0) => Some(true),
            Some(1) => Some(false),
            _ => None,
        }
    }
}

#[cfg(target_os = "macos")]
mod imp {
    use std::process::Command;

    fn quoted(s: &str) -> String {
        format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
    }

    pub fn ask(title: &str, text: &str) -> Option<bool> {
        let script = format!(
            "display dialog {} with title {} buttons {{\"Later\", \"Restart\"}} default button \"Restart\" with icon note",
            quoted(text),
            quoted(title)
        );
        let out = Command::new("/usr/bin/osascript").args(["-e", &script]).output().ok()?;
        if !out.status.success() {
            return None;
        }
        Some(String::from_utf8_lossy(&out.stdout).contains("button returned:Restart"))
    }
}

#[cfg(windows)]
mod imp {
    use windows_sys::Win32::UI::WindowsAndMessaging::{MessageBoxW, IDYES, MB_ICONINFORMATION, MB_SETFOREGROUND, MB_TOPMOST, MB_YESNO};

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(Some(0)).collect()
    }

    pub fn ask(title: &str, text: &str) -> Option<bool> {
        let (title, text) = (wide(title), wide(text));
        // SAFETY: both strings are NUL-terminated and outlive the call.
        let answer = unsafe { MessageBoxW(std::ptr::null_mut(), text.as_ptr(), title.as_ptr(), MB_YESNO | MB_ICONINFORMATION | MB_SETFOREGROUND | MB_TOPMOST) };
        match answer {
            0 => None,
            a => Some(a == IDYES),
        }
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
mod imp {
    pub fn ask(_: &str, _: &str) -> Option<bool> {
        None
    }
}
