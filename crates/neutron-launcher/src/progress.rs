//! A small progress window for work that happens before any engine is
//! available, such as downloading a particle's core on its first start.
//!
//! - macOS: an AppKit window, driven from the main thread.
//! - Windows: a Win32 window with a progress bar, driven from the calling
//!   thread.
//! - Linux: `zenity --progress`, when a display and zenity are present.
//!
//! Closing the window asks the work to stop ([`Progress::cancelled`]); if
//! it has not stopped a few seconds later, as when a download stalls, the
//! process exits. Where no window can be shown, [`run`] just runs the work.

use std::cell::Cell;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// How long work may run on after a cancel before the process exits.
const CANCEL_GRACE: Duration = Duration::from_secs(5);

/// What the window shows, set by the work and read by the window.
#[derive(Default)]
pub struct Progress {
    done: AtomicU64,
    total: AtomicU64,
    cancelled: AtomicBool,
    text: Mutex<String>,
}

impl Progress {
    /// Fills the bar to `done` of `total`.
    pub fn set(&self, done: u64, total: u64) {
        self.total.store(total, Ordering::Relaxed);
        self.done.store(done.min(total), Ordering::Relaxed);
    }
    /// The line of text above the bar. Once cancelled, it says so instead.
    pub fn set_text(&self, text: &str) {
        if !self.cancelled() {
            *self.text.lock().unwrap() = text.to_owned();
        }
    }
    /// Whether the user closed the window.
    pub fn cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Relaxed)
    }
    #[cfg_attr(not(any(target_os = "macos", windows, target_os = "linux")), allow(dead_code))]
    fn cancel(&self) {
        if !self.cancelled.swap(true, Ordering::Relaxed) {
            *self.text.lock().unwrap() = "Cancelling…".into();
        }
    }
    /// 0 to 1.
    #[cfg_attr(not(any(target_os = "macos", windows, target_os = "linux")), allow(dead_code))]
    fn fraction(&self) -> f64 {
        let total = self.total.load(Ordering::Relaxed);
        if total == 0 { 0.0 } else { self.done.load(Ordering::Relaxed) as f64 / total as f64 }
    }
    #[cfg_attr(not(any(target_os = "macos", windows, target_os = "linux")), allow(dead_code))]
    fn text(&self) -> String {
        self.text.lock().unwrap().clone()
    }
}

/// Whether [`run`] can show a window here.
pub fn available() -> bool {
    imp::available()
}

/// Runs `f` on another thread while a window titled `title` shows its
/// [`Progress`], and returns what `f` returns. Without a window, runs `f`.
/// When the window is closed and `f` has not returned [`CANCEL_GRACE`]
/// later, exits the process with status 1.
pub fn run<R: Send>(title: &str, f: impl FnOnce(&Progress) -> R + Send) -> R {
    let progress = Progress::default();
    if !imp::available() {
        return f(&progress);
    }
    std::thread::scope(|scope| {
        let worker = scope.spawn(|| f(&progress));
        let cancelled_at = Cell::new(None::<Instant>);
        imp::show(title, &progress, || {
            if worker.is_finished() {
                return true;
            }
            if progress.cancelled() {
                let at = cancelled_at.get().unwrap_or_else(Instant::now);
                cancelled_at.set(Some(at));
                if at.elapsed() > CANCEL_GRACE {
                    eprintln!("neutron: cancelled");
                    std::process::exit(1);
                }
            }
            false
        });
        worker.join().unwrap_or_else(|panic| std::panic::resume_unwind(panic))
    })
}

#[cfg(target_os = "macos")]
mod imp {
    use super::Progress;
    use objc2::rc::autoreleasepool;
    use objc2::{MainThreadMarker, MainThreadOnly};
    use objc2_app_kit::{
        NSApplication, NSApplicationActivationPolicy, NSBackingStoreType, NSEventMask, NSProgressIndicator, NSTextField, NSWindow, NSWindowStyleMask,
    };
    use objc2_foundation::{NSDate, NSDefaultRunLoopMode, NSPoint, NSRect, NSSize, NSString};

    pub fn available() -> bool {
        MainThreadMarker::new().is_some()
    }

    pub fn show(title: &str, progress: &Progress, finished: impl Fn() -> bool) {
        let mtm = MainThreadMarker::new().expect("checked by available");
        let app = NSApplication::sharedApplication(mtm);
        // No Dock icon: the particle's own bundle gets one once it starts.
        app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
        app.finishLaunching();
        let rect = |x: f64, y: f64, w: f64, h: f64| NSRect::new(NSPoint::new(x, y), NSSize::new(w, h));
        // SAFETY: a plain titled window, kept alive by `window` and not
        // released when closed, so `isVisible` stays safe to call.
        let window = unsafe {
            let w = NSWindow::initWithContentRect_styleMask_backing_defer(
                NSWindow::alloc(mtm),
                rect(0.0, 0.0, 440.0, 100.0),
                NSWindowStyleMask::Titled | NSWindowStyleMask::Closable,
                NSBackingStoreType::Buffered,
                false,
            );
            w.setReleasedWhenClosed(false);
            w
        };
        window.setTitle(&NSString::from_str(title));
        let label = NSTextField::labelWithString(&NSString::from_str(""), mtm);
        label.setFrame(rect(20.0, 56.0, 400.0, 20.0));
        let bar = NSProgressIndicator::initWithFrame(NSProgressIndicator::alloc(mtm), rect(20.0, 24.0, 400.0, 20.0));
        bar.setIndeterminate(false);
        bar.setMinValue(0.0);
        bar.setMaxValue(1.0);
        let content = window.contentView().expect("a window has a content view");
        content.addSubview(&label);
        content.addSubview(&bar);
        window.center();
        window.makeKeyAndOrderFront(None);
        #[allow(deprecated)]
        app.activateIgnoringOtherApps(true);
        let mut shown = String::new();
        while !finished() {
            autoreleasepool(|_| {
                let until = NSDate::dateWithTimeIntervalSinceNow(0.1);
                // SAFETY: NSDefaultRunLoopMode is a constant AppKit defines.
                let mode = unsafe { NSDefaultRunLoopMode };
                if let Some(event) = app.nextEventMatchingMask_untilDate_inMode_dequeue(NSEventMask::Any, Some(&until), mode, true) {
                    app.sendEvent(&event);
                }
            });
            // Closed, not merely hidden with the app.
            if !window.isVisible() && !app.isHidden() {
                progress.cancel();
            }
            bar.setDoubleValue(progress.fraction());
            let text = progress.text();
            if text != shown {
                label.setStringValue(&NSString::from_str(&text));
                shown = text;
            }
        }
        window.orderOut(None);
    }
}

#[cfg(windows)]
mod imp {
    use super::Progress;
    use std::sync::atomic::{AtomicBool, Ordering};
    use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
    use windows_sys::Win32::Graphics::Gdi::{GetStockObject, GetSysColorBrush, SetBkMode, COLOR_WINDOW, DEFAULT_GUI_FONT, HDC, TRANSPARENT};
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::Controls::{InitCommonControlsEx, ICC_PROGRESS_CLASS, INITCOMMONCONTROLSEX, PBM_SETPOS, PBM_SETRANGE32};
    use windows_sys::Win32::UI::WindowsAndMessaging::*;

    /// Set when the user closes the window; one window per process.
    static CLOSED: AtomicBool = AtomicBool::new(false);

    /// The open window's controls and what they show, for refresh().
    struct Ui {
        progress: *const Progress,
        label: HWND,
        bar: HWND,
        shown: String,
    }

    thread_local! {
        static UI: std::cell::RefCell<Option<Ui>> = const { std::cell::RefCell::new(None) };
    }

    const REFRESH_TIMER: usize = 1;

    /// Brings the bar and label up to date. Called from the loop in show()
    /// and on a timer, which keeps firing while Windows runs its own loop
    /// to move the window, when show()'s loop does not run.
    fn refresh() {
        UI.with_borrow_mut(|ui| {
            let Some(ui) = ui else { return };
            // SAFETY: show() sets the pointer to a Progress it borrows and
            // clears it before returning; the handles are its windows.
            unsafe {
                let progress = &*ui.progress;
                if CLOSED.load(Ordering::SeqCst) {
                    progress.cancel();
                }
                SendMessageW(ui.bar, PBM_SETPOS, (progress.fraction() * 1000.0) as WPARAM, 0);
                let text = progress.text();
                if text != ui.shown {
                    SetWindowTextW(ui.label, wide(&text).as_ptr());
                    ui.shown = text;
                }
            }
        });
    }

    pub fn available() -> bool {
        true
    }

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(Some(0)).collect()
    }

    unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        if msg == WM_CLOSE {
            // Closing cancels; the window goes away once the work stops.
            CLOSED.store(true, Ordering::SeqCst);
            return 0;
        }
        if msg == WM_TIMER && wparam == REFRESH_TIMER {
            refresh();
            return 0;
        }
        if msg == WM_CTLCOLORSTATIC {
            // The label on the window's own background, not grey.
            // SAFETY: for this message wparam is the label's device context.
            unsafe {
                SetBkMode(wparam as HDC, TRANSPARENT as _);
                return GetSysColorBrush(COLOR_WINDOW) as LRESULT;
            }
        }
        // SAFETY: the arguments are the ones Windows passed in.
        unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
    }

    pub fn show(title: &str, progress: &Progress, finished: impl Fn() -> bool) {
        CLOSED.store(false, Ordering::SeqCst);
        // SAFETY: plain Win32 calls on windows this function creates and
        // destroys; every pointer passed lives until the call returns.
        unsafe {
            let controls = INITCOMMONCONTROLSEX { dwSize: size_of::<INITCOMMONCONTROLSEX>() as u32, dwICC: ICC_PROGRESS_CLASS };
            InitCommonControlsEx(&controls);
            let instance = GetModuleHandleW(std::ptr::null());
            let class = wide("NeutronProgress");
            let wc = WNDCLASSW {
                lpfnWndProc: Some(wndproc),
                hInstance: instance,
                lpszClassName: class.as_ptr(),
                hCursor: LoadCursorW(std::ptr::null_mut(), IDC_ARROW),
                hbrBackground: (COLOR_WINDOW + 1) as usize as _,
                ..std::mem::zeroed()
            };
            RegisterClassW(&wc);
            let (w, h) = (460, 140);
            let x = (GetSystemMetrics(SM_CXSCREEN) - w) / 2;
            let y = (GetSystemMetrics(SM_CYSCREEN) - h) / 2;
            let title = wide(title);
            let window = CreateWindowExW(0, class.as_ptr(), title.as_ptr(), WS_CAPTION | WS_SYSMENU | WS_VISIBLE, x, y, w, h, std::ptr::null_mut(), std::ptr::null_mut(), instance, std::ptr::null());
            if window.is_null() {
                while !finished() {
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
                return;
            }
            let child = |class: &str, y: i32, height: i32| {
                let class = wide(class);
                CreateWindowExW(0, class.as_ptr(), std::ptr::null(), WS_CHILD | WS_VISIBLE, 16, y, w - 48, height, window, std::ptr::null_mut(), instance, std::ptr::null())
            };
            let label = child("STATIC", 16, 20);
            let bar = child("msctls_progress32", 48, 22);
            SendMessageW(label, WM_SETFONT, GetStockObject(DEFAULT_GUI_FONT) as WPARAM, 1);
            SendMessageW(bar, PBM_SETRANGE32, 0, 1000);
            SetForegroundWindow(window);
            UI.set(Some(Ui { progress, label, bar, shown: String::new() }));
            SetTimer(window, REFRESH_TIMER, 100, None);
            while !finished() {
                let mut msg: MSG = std::mem::zeroed();
                while PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_REMOVE) != 0 {
                    TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
                refresh();
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            KillTimer(window, REFRESH_TIMER);
            UI.set(None);
            DestroyWindow(window);
        }
    }
}

#[cfg(target_os = "linux")]
mod imp {
    use super::Progress;
    use std::io::Write;
    use std::process::{Command, Stdio};

    pub fn available() -> bool {
        let display = std::env::var_os("DISPLAY").is_some() || std::env::var_os("WAYLAND_DISPLAY").is_some();
        display && std::env::var_os("PATH").is_some_and(|p| std::env::split_paths(&p).any(|d| d.join("zenity").is_file()))
    }

    pub fn show(title: &str, progress: &Progress, finished: impl Fn() -> bool) {
        let child = Command::new("zenity")
            .args(["--progress", "--width=440", "--percentage=0", "--text= "])
            .arg(format!("--title={title}"))
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
        let Ok(mut child) = child else {
            while !finished() {
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            return;
        };
        let mut stdin = child.stdin.take().expect("piped");
        let started = std::time::Instant::now();
        let (mut percent, mut shown) = (u64::MAX, String::new());
        while !finished() {
            // zenity exits only when the user closes or cancels it: it is
            // never sent 100, which would let it close by itself. An exit
            // right away is zenity failing, such as with a stale DISPLAY:
            // then there is no window, and the work goes on without one.
            if matches!(child.try_wait(), Ok(Some(_))) {
                if started.elapsed() < std::time::Duration::from_secs(2) {
                    while !finished() {
                        std::thread::sleep(std::time::Duration::from_millis(50));
                    }
                    return;
                }
                progress.cancel();
            }
            let p = ((progress.fraction() * 100.0) as u64).min(99);
            let text = progress.text();
            if p != percent || text != shown {
                // "# text" sets the text; a pipe zenity closed is ignored.
                let _ = write!(stdin, "{p}\n# {}\n", text.replace('\n', " "));
                let _ = stdin.flush();
                (percent, shown) = (p, text);
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        let _ = child.kill();
        let _ = child.wait();
    }
}

#[cfg(not(any(target_os = "macos", windows, target_os = "linux")))]
mod imp {
    use super::Progress;
    pub fn available() -> bool {
        false
    }
    pub fn show(_title: &str, _progress: &Progress, _finished: impl Fn() -> bool) {}
}
