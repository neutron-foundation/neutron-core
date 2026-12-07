//! Creates, updates, and removes a real tray icon on macOS and Windows,
//! where CI has no other test that reaches the OS tray. (Linux's tray is
//! checked against a D-Bus session by hand; see docs/backend-api.md.)
//! Without the libtest harness, main runs on the process's main thread, as
//! `neutron run` does, which the macOS tray needs.

use neutron_launcher::tray::{self, Tray, TrayEvent};
use serde_json::json;
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// A 2x2 PNG: opaque red and half-transparent blue.
const ICON: &[u8] = &[137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 2, 0, 0, 0, 2, 8, 6, 0, 0, 0, 114, 182, 13, 36, 0, 0, 0, 17, 73, 68, 65, 84, 120, 156, 99, 248, 207, 192, 0, 66, 13, 12, 48, 6, 0, 62, 89, 6, 251, 192, 228, 254, 123, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130];

fn main() {
    if !cfg!(any(target_os = "macos", windows)) {
        println!("tray: skipped on this OS");
        return;
    }
    // A panicking relay must end `neutron run`, not leave the macOS event
    // loop spinning, and the loop ends with its worker, not some time later
    // when it next wakes up by itself.
    let started = Instant::now();
    assert!(std::panic::catch_unwind(|| tray::run_on_worker(|| panic!("expected panic"))).is_err());
    assert!(started.elapsed() < Duration::from_secs(5), "the event loop ended {:?} after its worker", started.elapsed());
    tray::run_on_worker(check);
    println!("tray: ok");
}

fn check() {
    let dir = std::env::temp_dir().join(format!("neutron-tray-it-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("icon.png"), ICON).unwrap();
    let menu = json!([
        { "id": "open", "label": "Open & Show" },
        { "type": "separator" },
        { "id": "mute", "label": "Mute", "type": "checkbox", "checked": true },
        { "label": "More", "submenu": [{ "id": "about", "label": "About", "enabled": false }] },
    ]);
    let spec = tray::parse_spec(&dir, &json!({ "icon": "icon.png", "tooltip": "Neutron test", "menu": menu })).unwrap();
    let (tx, events) = mpsc::channel::<TrayEvent>();
    let tray = Tray::new("dev.neutron.test", "Test", spec, Box::new(move |e| tx.send(e).unwrap())).expect("creating the tray icon");

    // Without an icon the tray shows a stock one (Windows) or the name (macOS).
    tray.update(tray::parse_spec(&dir, &json!({ "tooltip": "changed", "menu": [] })).unwrap()).expect("updating the tray icon");
    tray.update(tray::parse_spec(&dir, &json!({ "icon": "icon.png", "menu": menu })).unwrap()).expect("updating the tray icon");

    #[cfg(windows)]
    click_on_windows(&events);
    drop(tray);
    #[cfg(windows)]
    assert!(tray_window().is_null(), "the tray window is gone after drop");
    assert!(events.try_recv().is_err(), "no stray events");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[cfg(windows)]
fn tray_window() -> windows_sys::Win32::Foundation::HWND {
    let class: Vec<u16> = "NeutronTray".encode_utf16().chain([0]).collect();
    // SAFETY: looks up a window by its class name.
    unsafe { windows_sys::Win32::UI::WindowsAndMessaging::FindWindowW(class.as_ptr(), std::ptr::null()) }
}

/// Sends the icon's left-click message, as the shell does, to the tray
/// window (whose callback message is WM_APP + 1).
#[cfg(windows)]
fn click_on_windows(events: &mpsc::Receiver<TrayEvent>) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_APP, WM_LBUTTONUP};
    use windows_sys::Win32::UI::WindowsAndMessaging::{SendMessageW, WM_CLOSE};
    let hwnd = tray_window();
    assert!(!hwnd.is_null(), "the tray window exists");
    // Others can ask a top-level window to close, as `taskkill` does: the
    // tray reports it, and stays until it is dropped.
    // SAFETY: sending to a live window.
    unsafe { SendMessageW(hwnd, WM_CLOSE, 0, 0) };
    assert_eq!(events.recv_timeout(Duration::from_secs(5)).unwrap(), TrayEvent::CloseRequested);
    assert_eq!(tray_window(), hwnd, "WM_CLOSE leaves the tray window");
    // SAFETY: posting to a live window.
    assert!(unsafe { PostMessageW(hwnd, WM_APP + 1, 1, WM_LBUTTONUP as isize) } != 0);
    assert_eq!(events.recv_timeout(Duration::from_secs(5)).unwrap(), TrayEvent::Clicked);
}
