//! The particle's tray icon (`tray.set`, `tray.remove`; see
//! docs/backend-api.md). The tray belongs to the OS, not the engine, so the
//! launcher owns it and it works with every core.
//!
//! Linux uses the StatusNotifierItem D-Bus protocol, which KDE, GNOME with
//! the AppIndicator extension, and most other desktops show. Windows uses a
//! notification area icon (`Shell_NotifyIconW`) on a thread of its own.
//! macOS uses an `NSStatusItem`, which AppKit allows only on the main thread
//! while it runs an event loop: `run_on_worker` gives it that thread.

use neutron_protocol as protocol;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::path::Path;

/// Most items in a menu, counting submenus.
const MAX_ITEMS: usize = 256;
const MAX_DEPTH: usize = 4;

/// A menu item as `tray.set` receives it.
// Unused where there is no tray.
#[cfg_attr(not(any(target_os = "linux", target_os = "macos", windows)), allow(dead_code))]
#[derive(Debug, Clone, PartialEq)]
pub enum Item {
    Normal { id: String, label: String, enabled: bool },
    Checkbox { id: String, label: String, enabled: bool, checked: bool },
    Separator,
    Submenu { label: String, enabled: bool, items: Vec<Item> },
}

/// Parses and checks a `menu` array. Items need a `label` and (except
/// separators and submenus) a string `id` that no other item of the menu
/// has: a click is reported, and a checkbox found and flipped, by its id.
pub fn parse_menu(menu: &Value) -> Result<Vec<Item>, Value> {
    let (mut count, mut ids) = (0, HashSet::new());
    parse_items(menu, 1, &mut count, &mut ids)
}

fn parse_items<'a>(menu: &'a Value, depth: usize, count: &mut usize, ids: &mut HashSet<&'a str>) -> Result<Vec<Item>, Value> {
    let bad = |m: String| protocol::error("bad_params", m);
    let Some(list) = menu.as_array() else { return Err(bad("menu must be an array".into())) };
    if depth > MAX_DEPTH {
        return Err(bad(format!("menus nest at most {MAX_DEPTH} deep")));
    }
    let mut out = Vec::new();
    for item in list {
        *count += 1;
        if *count > MAX_ITEMS {
            return Err(bad(format!("a menu has at most {MAX_ITEMS} items")));
        }
        let kind = item["type"].as_str().unwrap_or("normal");
        if kind == "separator" {
            out.push(Item::Separator);
            continue;
        }
        let label = item["label"].as_str().ok_or_else(|| bad("menu item without a label".into()))?.to_owned();
        let enabled = item["enabled"].as_bool().unwrap_or(true);
        if let Some(sub) = item.get("submenu") {
            out.push(Item::Submenu { label, enabled, items: parse_items(sub, depth + 1, count, ids)? });
            continue;
        }
        let id = item["id"].as_str().filter(|s| !s.is_empty() && s.len() <= 128).ok_or_else(|| bad(format!("menu item {label:?} needs an id")))?;
        if !ids.insert(id) {
            return Err(bad(format!("two menu items have the id {id:?}")));
        }
        let id = id.to_owned();
        out.push(match kind {
            "normal" => Item::Normal { id, label, enabled },
            "checkbox" => Item::Checkbox { id, label, enabled, checked: item["checked"].as_bool().unwrap_or(false) },
            other => return Err(bad(format!("unknown menu item type {other:?}"))),
        });
    }
    Ok(out)
}

/// What the tray reports to the launcher's event loop.
#[cfg_attr(not(any(target_os = "linux", target_os = "macos", windows)), allow(dead_code))]
#[derive(Debug, Clone, PartialEq)]
pub enum TrayEvent {
    /// The icon was activated (usually a left click).
    Clicked,
    /// A menu item was chosen. `checked` is the checkbox's new state.
    MenuClicked { id: String, checked: Option<bool> },
    /// The OS asked the launcher to close, through the tray's window on
    /// Windows (as `taskkill` does). The launcher quits the particle.
    CloseRequested,
}

impl TrayEvent {
    /// The event the backend gets, if this is one for the backend.
    pub fn to_message(&self) -> Option<(String, Value)> {
        Some(match self {
            TrayEvent::Clicked => ("tray.clicked".into(), json!({})),
            TrayEvent::MenuClicked { id, checked: None } => ("tray.menuClicked".into(), json!({ "id": id })),
            TrayEvent::MenuClicked { id, checked: Some(c) } => ("tray.menuClicked".into(), json!({ "id": id, "checked": c })),
            TrayEvent::CloseRequested => return None,
        })
    }
}

/// Reads a PNG icon inside the particle directory.
fn read_icon(particle_dir: &Path, rel: &str) -> Result<Vec<u8>, Value> {
    let bad = |m: String| protocol::error("bad_params", m);
    let rel_path = Path::new(rel);
    if rel_path.is_absolute() || rel_path.components().any(|c| !matches!(c, std::path::Component::Normal(_))) {
        return Err(bad(format!("icon {rel:?} must be a relative path inside the particle")));
    }
    let root = std::fs::canonicalize(particle_dir).map_err(|e| bad(e.to_string()))?;
    let path = std::fs::canonicalize(root.join(rel_path)).map_err(|e| bad(format!("icon {rel:?}: {e}")))?;
    if !path.starts_with(&root) {
        return Err(bad(format!("icon {rel:?} is outside the particle")));
    }
    let bytes = std::fs::read(&path).map_err(|e| bad(format!("icon {rel:?}: {e}")))?;
    if bytes.len() < 24 || bytes.len() > 1 << 20 || !bytes.starts_with(b"\x89PNG\r\n\x1a\n") || &bytes[12..16] != b"IHDR" {
        return Err(bad(format!("icon {rel:?} must be a PNG of at most 1 MiB")));
    }
    // Checked here, before any decoder allocates for it.
    let dimension = |at: usize| u32::from_be_bytes(bytes[at..at + 4].try_into().expect("4 bytes"));
    if dimension(16) > 1024 || dimension(20) > 1024 {
        return Err(bad(format!("icon {rel:?} is larger than 1024x1024")));
    }
    Ok(bytes)
}

/// The parsed `tray.set` parameters.
// Unused where there is no tray.
#[cfg_attr(not(any(target_os = "linux", target_os = "macos", windows)), allow(dead_code))]
#[derive(Debug, Clone)]
pub struct Spec {
    pub tooltip: String,
    pub icon_png: Option<Vec<u8>>,
    pub menu: Vec<Item>,
}

pub fn parse_spec(particle_dir: &Path, params: &Value) -> Result<Spec, Value> {
    Ok(Spec {
        tooltip: params["tooltip"].as_str().unwrap_or_default().to_owned(),
        icon_png: params["icon"].as_str().map(|p| read_icon(particle_dir, p)).transpose()?,
        menu: match params.get("menu") {
            Some(m) => parse_menu(m)?,
            None => Vec::new(),
        },
    })
}

/// Flips a checkbox, as a native menu does, and returns its new state.
#[cfg_attr(not(any(target_os = "linux", target_os = "macos", windows)), allow(dead_code))]
fn toggle(list: &mut [Item], target: &str) -> Option<bool> {
    for item in list {
        match item {
            Item::Checkbox { id, checked, .. } if id == target => {
                *checked = !*checked;
                return Some(*checked);
            }
            Item::Submenu { items, .. } => {
                if let Some(c) = toggle(items, target) {
                    return Some(c);
                }
            }
            _ => {}
        }
    }
    None
}

/// A decoded icon: straight (not premultiplied) RGBA, row by row.
#[cfg(any(target_os = "linux", windows))]
struct Rgba {
    width: u32,
    height: u32,
    pixels: Vec<u8>,
}

/// Decodes an icon from `read_icon`, which bounds its size.
#[cfg(any(target_os = "linux", windows))]
fn decode_png(png_bytes: &[u8]) -> Result<Rgba, Value> {
    let bad = |m: String| protocol::error("bad_params", format!("icon: {m}"));
    let mut decoder = png::Decoder::new(std::io::Cursor::new(png_bytes));
    decoder.set_transformations(png::Transformations::normalize_to_color8() | png::Transformations::ALPHA);
    let mut reader = decoder.read_info().map_err(|e| bad(e.to_string()))?;
    let mut buf = vec![0; reader.output_buffer_size().ok_or_else(|| bad("too large".into()))?];
    let frame = reader.next_frame(&mut buf).map_err(|e| bad(e.to_string()))?;
    let pixels = match frame.color_type {
        png::ColorType::Rgba => buf[..frame.buffer_size()].to_vec(),
        png::ColorType::GrayscaleAlpha => buf[..frame.buffer_size()].chunks(2).flat_map(|p| [p[0], p[0], p[0], p[1]]).collect(),
        other => return Err(bad(format!("unexpected PNG color type {other:?}"))),
    };
    Ok(Rgba { width: frame.width, height: frame.height, pixels })
}

/// Scales `icon` into a `size`×`size` square as BGRA (what Windows icons
/// take), keeping its aspect ratio and centering it. Shrinking averages the
/// covered pixels, weighted by alpha so transparent ones add no color;
/// growing repeats pixels.
#[cfg(any(windows, all(test, target_os = "linux")))]
fn bgra_square(icon: &Rgba, size: u32) -> Vec<u8> {
    let (w, h, s) = (icon.width as usize, icon.height as usize, size as usize);
    let longest = w.max(h).max(1);
    let (dw, dh) = ((w * s / longest).max(1), (h * s / longest).max(1));
    let (ox, oy) = ((s - dw) / 2, (s - dh) / 2);
    let span = |i: usize, src: usize, dst: usize| (i * src / dst, ((i + 1) * src / dst).max(i * src / dst + 1));
    let mut out = vec![0; s * s * 4];
    for y in 0..dh {
        let (y0, y1) = span(y, h, dh);
        for x in 0..dw {
            let (x0, x1) = span(x, w, dw);
            let (mut sum, mut n) = ([0u64; 4], 0u64);
            for sy in y0..y1 {
                for sx in x0..x1 {
                    let p = &icon.pixels[(sy * w + sx) * 4..][..4];
                    let a = u64::from(p[3]);
                    sum = [sum[0] + u64::from(p[0]) * a, sum[1] + u64::from(p[1]) * a, sum[2] + u64::from(p[2]) * a, sum[3] + a];
                    n += 1;
                }
            }
            // Fully transparent stays zero.
            let Some(alpha) = std::num::NonZeroU64::new(sum[3]) else { continue };
            let o = ((y + oy) * s + x + ox) * 4;
            out[o..o + 4].copy_from_slice(&[(sum[2] / alpha) as u8, (sum[1] / alpha) as u8, (sum[0] / alpha) as u8, (sum[3] / n) as u8]);
        }
    }
    out
}

/// Runs `f`, the launcher's relay, so that the tray can work. On macOS,
/// called on the main thread, it runs `f` on a worker thread and AppKit's
/// event loop on the main thread until `f` returns. Elsewhere, and off the
/// main thread, it just runs `f` (there the macOS tray is `unsupported`).
#[cfg(not(target_os = "macos"))]
pub fn run_on_worker<R: Send>(f: impl FnOnce() -> R + Send) -> R {
    f()
}

#[cfg(target_os = "macos")]
pub use imp::run_on_worker;

pub use imp::Tray;

#[cfg(target_os = "linux")]
mod imp {
    use super::{decode_png, toggle, Item, Spec, TrayEvent};
    use ksni::blocking::{Handle, TrayMethods};
    use ksni::menu::{CheckmarkItem, StandardItem, SubMenu};
    use ksni::MenuItem;
    use neutron_protocol as protocol;
    use serde_json::Value;

    struct Sni {
        id: String,
        title: String,
        spec: Spec,
        pixmap: Vec<ksni::Icon>,
        events: Box<dyn Fn(TrayEvent) + Send>,
    }

    /// PNG to the ARGB32, network byte order, that StatusNotifierItem wants.
    fn pixmap(png_bytes: &[u8]) -> Result<Vec<ksni::Icon>, Value> {
        let icon = decode_png(png_bytes)?;
        let data = icon.pixels.chunks(4).flat_map(|p| [p[3], p[0], p[1], p[2]]).collect();
        Ok(vec![ksni::Icon { width: icon.width as i32, height: icon.height as i32, data }])
    }

    fn items(list: &[Item]) -> Vec<MenuItem<Sni>> {
        list.iter()
            .map(|item| match item {
                Item::Separator => MenuItem::Separator,
                Item::Normal { id, label, enabled } => {
                    let id = id.clone();
                    StandardItem {
                        label: escape(label),
                        enabled: *enabled,
                        activate: Box::new(move |t: &mut Sni| (t.events)(TrayEvent::MenuClicked { id: id.clone(), checked: None })),
                        ..Default::default()
                    }
                    .into()
                }
                Item::Checkbox { id, label, enabled, checked } => {
                    let id = id.clone();
                    CheckmarkItem {
                        label: escape(label),
                        enabled: *enabled,
                        checked: *checked,
                        activate: Box::new(move |t: &mut Sni| {
                            let now = toggle(&mut t.spec.menu, &id);
                            (t.events)(TrayEvent::MenuClicked { id: id.clone(), checked: now });
                        }),
                        ..Default::default()
                    }
                    .into()
                }
                Item::Submenu { label, enabled, items: sub } => {
                    SubMenu { label: escape(label), enabled: *enabled, submenu: items(sub), ..Default::default() }.into()
                }
            })
            .collect()
    }

    /// Labels are shown as given: `_` marks an access key in SNI menus.
    fn escape(label: &str) -> String {
        label.replace('_', "__")
    }

    impl ksni::Tray for Sni {
        fn id(&self) -> String {
            self.id.clone()
        }
        fn title(&self) -> String {
            self.title.clone()
        }
        fn icon_name(&self) -> String {
            // A generic application icon when the particle gives none.
            if self.pixmap.is_empty() { "application-x-executable".into() } else { String::new() }
        }
        fn icon_pixmap(&self) -> Vec<ksni::Icon> {
            self.pixmap.clone()
        }
        fn tool_tip(&self) -> ksni::ToolTip {
            ksni::ToolTip { title: self.spec.tooltip.clone(), ..Default::default() }
        }
        fn activate(&mut self, _x: i32, _y: i32) {
            (self.events)(TrayEvent::Clicked);
        }
        fn menu(&self) -> Vec<MenuItem<Self>> {
            items(&self.spec.menu)
        }
    }

    pub struct Tray(Handle<Sni>);

    impl Tray {
        pub fn new(id: &str, title: &str, spec: Spec, events: Box<dyn Fn(TrayEvent) + Send>) -> Result<Tray, Value> {
            let pixmap = match &spec.icon_png {
                Some(png) => pixmap(png)?,
                None => Vec::new(),
            };
            let sni = Sni { id: id.to_owned(), title: title.to_owned(), spec, pixmap, events };
            sni.spawn().map(Tray).map_err(|e| protocol::error("unsupported", format!("no system tray: {e}")))
        }

        pub fn update(&self, spec: Spec) -> Result<(), Value> {
            let pixmap = match &spec.icon_png {
                Some(png) => pixmap(png)?,
                None => Vec::new(),
            };
            self.0.update(move |t| {
                t.spec = spec;
                t.pixmap = pixmap;
            });
            Ok(())
        }
    }

    impl Drop for Tray {
        fn drop(&mut self) {
            self.0.shutdown().wait();
        }
    }
}

#[cfg(target_os = "macos")]
mod imp {
    use super::{toggle, Item, Spec, TrayEvent};
    use dispatch2::DispatchQueue;
    use neutron_protocol as protocol;
    use objc2::rc::{autoreleasepool, Retained};
    use objc2::runtime::AnyObject;
    use objc2::{define_class, msg_send, sel, AnyThread, MainThreadMarker, MainThreadOnly};
    use objc2_app_kit::{
        NSApplication, NSApplicationActivationPolicy, NSControlStateValueOff, NSControlStateValueOn, NSEvent, NSEventMask, NSEventModifierFlags, NSEventType,
        NSImage, NSMenu, NSMenuItem, NSStatusBar, NSStatusItem, NSVariableStatusItemLength,
    };
    use objc2_foundation::{NSData, NSDate, NSDefaultRunLoopMode, NSObject, NSPoint, NSSize, NSString};
    use serde_json::Value;
    use std::cell::RefCell;
    use std::sync::atomic::{AtomicBool, Ordering};

    /// Set while the main thread runs AppKit's loop in `run_on_worker`.
    static LOOP_RUNNING: AtomicBool = AtomicBool::new(false);

    /// How long the loop waits for an event before it looks again whether
    /// the worker has ended. `Finished` wakes it at once; this is only for
    /// a wake-up that got lost.
    const WAKE_AT_LEAST_EVERY: f64 = 10.0;

    /// Held by the worker while `f` runs. Dropped when `f` returns or
    /// panics, it tells the main thread's loop to end.
    struct Finished<'a>(&'a AtomicBool);

    impl Drop for Finished<'_> {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
            // The loop waits for an event, so post one. Only the main
            // thread may, and its queue runs while it waits.
            DispatchQueue::main().exec_async(|| {
                let Some(mtm) = MainThreadMarker::new() else { return };
                let event = NSEvent::otherEventWithType_location_modifierFlags_timestamp_windowNumber_context_subtype_data1_data2(
                    NSEventType::ApplicationDefined,
                    NSPoint::new(0.0, 0.0),
                    NSEventModifierFlags::empty(),
                    0.0,
                    0,
                    None,
                    0,
                    0,
                    0,
                );
                if let Some(event) = event {
                    NSApplication::sharedApplication(mtm).postEvent_atStart(&event, true);
                }
            });
        }
    }

    pub fn run_on_worker<R: Send>(f: impl FnOnce() -> R + Send) -> R {
        let Some(mtm) = MainThreadMarker::new() else { return f() };
        let app = NSApplication::sharedApplication(mtm);
        // No Dock icon and no menu bar: the launcher stays in the background.
        app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
        app.finishLaunching();
        let done = AtomicBool::new(false);
        LOOP_RUNNING.store(true, Ordering::SeqCst);
        let result = std::thread::scope(|scope| {
            let worker = scope.spawn(|| {
                // Dropped after everything in `f`, also when `f` panics, so
                // the loop still runs for a tray dropped while unwinding.
                let _finished = Finished(&done);
                f()
            });
            // Waiting for events also runs blocks on the main queue, which
            // is how the worker reaches the tray.
            while !done.load(Ordering::SeqCst) {
                // As [NSApp run] does, drain what AppKit autoreleases each turn.
                autoreleasepool(|_| {
                    let until = NSDate::dateWithTimeIntervalSinceNow(WAKE_AT_LEAST_EVERY);
                    // SAFETY: NSDefaultRunLoopMode is a constant AppKit defines.
                    let mode = unsafe { NSDefaultRunLoopMode };
                    if let Some(event) = app.nextEventMatchingMask_untilDate_inMode_dequeue(NSEventMask::Any, Some(&until), mode, true) {
                        app.sendEvent(&event);
                    }
                });
            }
            worker.join()
        });
        LOOP_RUNNING.store(false, Ordering::SeqCst);
        result.unwrap_or_else(|panic| std::panic::resume_unwind(panic))
    }

    /// The tray, owned by the main thread.
    struct State {
        item: Retained<NSStatusItem>,
        target: Retained<Target>,
        title: String,
        spec: Spec,
        events: Box<dyn Fn(TrayEvent) + Send>,
    }

    thread_local! {
        static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
    }

    define_class!(
        // SAFETY: NSObject has no subclassing requirements, and Target has
        // no Drop.
        #[unsafe(super(NSObject))]
        #[thread_kind = MainThreadOnly]
        #[name = "NeutronTrayTarget"]
        struct Target;

        impl Target {
            #[unsafe(method(menuItemClicked:))]
            fn menu_item_clicked(&self, sender: &NSMenuItem) {
                STATE.with_borrow_mut(|state| {
                    let Some(s) = state else { return };
                    // The id travels on the item, so a click in a menu that
                    // was open while tray.set replaced it still names its item.
                    let Some(id) = sender.representedObject().and_then(|o| o.downcast::<NSString>().ok()).map(|id| id.to_string()) else { return };
                    // None for items that are not (or no longer) checkboxes.
                    let checked = toggle(&mut s.spec.menu, &id);
                    if let Some(c) = checked {
                        sender.setState(if c { NSControlStateValueOn } else { NSControlStateValueOff });
                    }
                    (s.events)(TrayEvent::MenuClicked { id, checked });
                });
            }

            #[unsafe(method(buttonClicked:))]
            fn button_clicked(&self, _sender: Option<&AnyObject>) {
                STATE.with_borrow(|state| {
                    if let Some(s) = state {
                        (s.events)(TrayEvent::Clicked);
                    }
                });
            }
        }
    );

    impl Target {
        fn new(mtm: MainThreadMarker) -> Retained<Target> {
            // SAFETY: plain NSObject initialization.
            unsafe { msg_send![Target::alloc(mtm), init] }
        }
    }

    fn build_menu(list: &[Item], target: &Target, mtm: MainThreadMarker) -> Retained<NSMenu> {
        let menu = NSMenu::new(mtm);
        menu.setAutoenablesItems(false);
        for item in list {
            let (label, enabled) = match item {
                Item::Separator => {
                    menu.addItem(&NSMenuItem::separatorItem(mtm));
                    continue;
                }
                Item::Normal { label, enabled, .. } | Item::Checkbox { label, enabled, .. } | Item::Submenu { label, enabled, .. } => (label, *enabled),
            };
            let action = if matches!(item, Item::Submenu { .. }) { None } else { Some(sel!(menuItemClicked:)) };
            // SAFETY: the action is a method of `target`, which outlives the
            // menu (both are replaced together in `apply`).
            let entry = unsafe { NSMenuItem::initWithTitle_action_keyEquivalent(NSMenuItem::alloc(mtm), &NSString::from_str(label), action, &NSString::new()) };
            entry.setEnabled(enabled);
            match item {
                Item::Normal { id, .. } | Item::Checkbox { id, .. } => {
                    // SAFETY: as above; the represented object is the
                    // NSString menuItemClicked: reads.
                    unsafe {
                        entry.setTarget(Some(target));
                        entry.setRepresentedObject(Some(&NSString::from_str(id)));
                    }
                    if let Item::Checkbox { checked, .. } = item {
                        entry.setState(if *checked { NSControlStateValueOn } else { NSControlStateValueOff });
                    }
                }
                Item::Submenu { items, .. } => entry.setSubmenu(Some(&build_menu(items, target, mtm))),
                Item::Separator => unreachable!(),
            }
            menu.addItem(&entry);
        }
        menu
    }

    /// Shows `s.spec`: icon (or the particle name without one), tooltip, and
    /// menu. With a menu, a click opens it, as with every macOS status item;
    /// without one, a click is reported.
    fn apply(s: &mut State, mtm: MainThreadMarker) -> Result<(), Value> {
        let button = s.item.button(mtm).ok_or_else(|| protocol::error("internal", "status item without a button"))?;
        match &s.spec.icon_png {
            Some(png) => {
                let image = NSImage::initWithData(NSImage::alloc(), &NSData::with_bytes(png))
                    .ok_or_else(|| protocol::error("bad_params", "icon: macOS cannot read this PNG"))?;
                // The menu bar is 22 points high; 18 leaves the usual margin.
                let size = image.size();
                let height = 18.0;
                let width = if size.height > 0.0 { (size.width * height / size.height).min(36.0) } else { height };
                image.setSize(NSSize::new(width, height));
                button.setImage(Some(&image));
                button.setTitle(&NSString::new());
            }
            None => {
                button.setImage(None);
                button.setTitle(&NSString::from_str(&s.title));
            }
        }
        button.setToolTip((!s.spec.tooltip.is_empty()).then(|| NSString::from_str(&s.spec.tooltip)).as_deref());
        if s.spec.menu.is_empty() {
            s.item.setMenu(None);
            // SAFETY: `target` lives as long as the status item.
            unsafe {
                button.setTarget(Some(&s.target));
                button.setAction(Some(sel!(buttonClicked:)));
            }
        } else {
            let menu = build_menu(&s.spec.menu, &s.target, mtm);
            s.item.setMenu(Some(&menu));
        }
        Ok(())
    }

    /// Runs `f` on the main thread (inline when already on it) and waits.
    /// From another thread it waits forever unless `main_reachable`.
    use dispatch2::run_on_main as on_main;

    /// Whether `on_main` returns: this is the main thread, or its loop runs.
    fn main_reachable() -> bool {
        LOOP_RUNNING.load(Ordering::SeqCst) || MainThreadMarker::new().is_some()
    }

    /// Made only by `new`, which sets STATE; at most one at a time.
    pub struct Tray(());

    impl Tray {
        pub fn new(_id: &str, title: &str, spec: Spec, events: Box<dyn Fn(TrayEvent) + Send>) -> Result<Tray, Value> {
            if !LOOP_RUNNING.load(Ordering::SeqCst) {
                return Err(protocol::error("unsupported", "the macOS tray needs the launcher on the main thread"));
            }
            if on_main(|_| STATE.with_borrow(Option::is_some)) {
                return Err(protocol::error("internal", "there is a tray already"));
            }
            let title = title.to_owned();
            on_main(move |mtm| {
                let item = NSStatusBar::systemStatusBar().statusItemWithLength(NSVariableStatusItemLength);
                let mut state = State { item, target: Target::new(mtm), title, spec, events };
                if let Err(e) = apply(&mut state, mtm) {
                    NSStatusBar::systemStatusBar().removeStatusItem(&state.item);
                    return Err(e);
                }
                STATE.set(Some(state));
                Ok(Tray(()))
            })
        }

        pub fn update(&self, spec: Spec) -> Result<(), Value> {
            if !main_reachable() {
                return Err(protocol::error("internal", "the tray's event loop has ended"));
            }
            on_main(move |mtm| {
                STATE.with_borrow_mut(|state| {
                    let s = state.as_mut().expect("a Tray has a state");
                    let old = std::mem::replace(&mut s.spec, spec);
                    apply(s, mtm).inspect_err(|_| {
                        s.spec = old;
                        let _ = apply(s, mtm);
                    })
                })
            })
        }
    }

    impl Drop for Tray {
        fn drop(&mut self) {
            // After the loop, only the main thread can remove the item;
            // elsewhere it stays until the process ends.
            if !main_reachable() {
                return;
            }
            on_main(|_| {
                if let Some(s) = STATE.take() {
                    NSStatusBar::systemStatusBar().removeStatusItem(&s.item);
                }
            });
        }
    }
}

#[cfg(windows)]
mod imp {
    use super::{bgra_square, decode_png, toggle, Item, Rgba, Spec, TrayEvent};
    use neutron_protocol as protocol;
    use serde_json::Value;
    use std::cell::RefCell;
    use std::ptr::{null, null_mut};
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::mpsc::{self, Receiver, Sender};
    use std::thread::JoinHandle;
    use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
    use windows_sys::Win32::Graphics::Gdi::{CreateBitmap, CreateDIBSection, DeleteObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS};
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::HiDpi::{SetThreadDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2};
    use windows_sys::Win32::UI::Shell::{Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        AppendMenuW, CreateIconIndirect, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyIcon, DestroyMenu, DestroyWindow, DispatchMessageW,
        GetCursorPos, GetMessageW, GetSystemMetrics, LoadIconW, PostMessageW, PostQuitMessage, RegisterClassW, RegisterWindowMessageW, SetForegroundWindow,
        TrackPopupMenu, TranslateMessage, HICON, HMENU, ICONINFO, IDI_APPLICATION, MF_CHECKED, MF_GRAYED, MF_POPUP, MF_SEPARATOR, MF_STRING, MSG,
        SM_CXSMICON, TPM_NONOTIFY, TPM_RETURNCMD, TPM_RIGHTBUTTON, WM_APP, WM_CLOSE, WM_DESTROY, WM_LBUTTONUP, WM_NULL, WM_RBUTTONUP, WNDCLASSW, WS_OVERLAPPED,
    };

    /// The icon's callback message.
    const WM_TRAY: u32 = WM_APP + 1;
    /// Commands are waiting in the queue.
    const WM_COMMANDS: u32 = WM_APP + 2;
    /// Explorer's broadcast after it restarts, when icons must be added again.
    static TASKBAR_CREATED: AtomicU32 = AtomicU32::new(0);

    enum Command {
        Update(Spec, Option<Rgba>),
        Remove,
    }

    /// The tray, owned by its thread.
    struct State {
        /// The particle's icon, or `None` for the stock application icon.
        icon: Option<HICON>,
        spec: Spec,
        events: Box<dyn Fn(TrayEvent) + Send>,
        commands: Receiver<Command>,
    }

    thread_local! {
        static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
    }

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain([0]).collect()
    }

    /// An icon of the small-icon size from straight RGBA. That size follows
    /// the display's scale because the tray thread is DPI-aware (see `run`).
    fn make_icon(image: &Rgba) -> Option<HICON> {
        // SAFETY: plain GDI calls; `bits` points to size*size*4 bytes.
        unsafe {
            let size = GetSystemMetrics(SM_CXSMICON).clamp(16, 256) as u32;
            let pixels = bgra_square(image, size);
            let mut info: BITMAPINFO = std::mem::zeroed();
            info.bmiHeader = BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: size as i32,
                biHeight: -(size as i32), // top-down rows
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB,
                ..std::mem::zeroed()
            };
            let mut bits = null_mut();
            let color = CreateDIBSection(null_mut(), &info, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
            if color.is_null() || bits.is_null() {
                return None;
            }
            std::ptr::copy_nonoverlapping(pixels.as_ptr(), bits.cast::<u8>(), pixels.len());
            // An all-zero mask: the color bitmap's alpha decides.
            let mask_bits = vec![0u8; (size.div_ceil(16) * 2 * size) as usize];
            let mask = CreateBitmap(size as i32, size as i32, 1, 1, mask_bits.as_ptr().cast());
            let icon = CreateIconIndirect(&ICONINFO { fIcon: 1, xHotspot: 0, yHotspot: 0, hbmMask: mask, hbmColor: color });
            DeleteObject(color);
            DeleteObject(mask);
            (!icon.is_null()).then_some(icon)
        }
    }

    /// Calls Shell_NotifyIconW. Never call it while STATE is borrowed: it
    /// waits on Explorer, and meanwhile this thread handles sent messages,
    /// such as the icon's callbacks, that borrow STATE.
    fn notify(hwnd: HWND, icon: Option<HICON>, tooltip: &str, message: u32) -> bool {
        // SAFETY: NOTIFYICONDATAW is plain data; zero is valid for every field.
        let mut data: NOTIFYICONDATAW = unsafe { std::mem::zeroed() };
        data.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
        data.hWnd = hwnd;
        data.uID = 1;
        if message != NIM_DELETE {
            data.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
            data.uCallbackMessage = WM_TRAY;
            // SAFETY: loads a stock icon.
            data.hIcon = icon.unwrap_or_else(|| unsafe { LoadIconW(null_mut(), IDI_APPLICATION) });
            for (dst, src) in data.szTip.iter_mut().zip(tooltip.encode_utf16().take(127)) {
                *dst = src;
            }
        }
        // SAFETY: `data` is initialized as the call needs.
        unsafe { Shell_NotifyIconW(message, &data) != 0 }
    }

    fn destroy_icon(icon: Option<HICON>) {
        if let Some(icon) = icon {
            // SAFETY: an icon this tray created and no longer shows.
            unsafe { DestroyIcon(icon) };
        }
    }

    /// What `notify` needs, copied out of STATE.
    fn shown() -> Option<(Option<HICON>, String)> {
        STATE.with_borrow(|s| s.as_ref().map(|s| (s.icon, s.spec.tooltip.clone())))
    }

    /// Builds the menu; `commands[n - 1]` is command `n`'s id and whether it
    /// is a checkbox.
    fn build_menu(list: &[Item], commands: &mut Vec<(String, bool)>) -> HMENU {
        // SAFETY: plain menu calls; DestroyMenu on the root frees submenus.
        unsafe {
            let menu = CreatePopupMenu();
            for item in list {
                let disabled = |enabled: bool| if enabled { 0 } else { MF_GRAYED };
                match item {
                    Item::Separator => AppendMenuW(menu, MF_SEPARATOR, 0, null()),
                    Item::Normal { id, label, enabled } | Item::Checkbox { id, label, enabled, .. } => {
                        let checked = matches!(item, Item::Checkbox { checked: true, .. });
                        commands.push((id.clone(), matches!(item, Item::Checkbox { .. })));
                        let flags = MF_STRING | disabled(*enabled) | if checked { MF_CHECKED } else { 0 };
                        AppendMenuW(menu, flags, commands.len(), wide(&escape(label)).as_ptr())
                    }
                    Item::Submenu { label, enabled, items } => {
                        let sub = build_menu(items, commands);
                        AppendMenuW(menu, MF_STRING | MF_POPUP | disabled(*enabled), sub as usize, wide(&escape(label)).as_ptr())
                    }
                };
            }
            menu
        }
    }

    /// Labels are shown as given: `&` marks an access key in Windows menus.
    fn escape(label: &str) -> String {
        label.replace('&', "&&")
    }

    fn show_menu(hwnd: HWND) {
        let mut commands = Vec::new();
        let Some(menu) = STATE.with_borrow(|s| s.as_ref().filter(|s| !s.spec.menu.is_empty()).map(|s| build_menu(&s.spec.menu, &mut commands))) else {
            return;
        };
        // SAFETY: plain window and menu calls. The state is not borrowed
        // while the menu's modal loop runs, since it dispatches messages.
        let chosen = unsafe {
            let mut at = POINT { x: 0, y: 0 };
            GetCursorPos(&mut at);
            // Without this, the menu does not close when the user clicks
            // elsewhere.
            SetForegroundWindow(hwnd);
            let chosen = TrackPopupMenu(menu, TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_NONOTIFY, at.x, at.y, 0, hwnd, null());
            PostMessageW(hwnd, WM_NULL, 0, 0);
            DestroyMenu(menu);
            chosen
        };
        let Some((id, checkbox)) = usize::try_from(chosen).ok().and_then(|n| n.checked_sub(1)).and_then(|i| commands.get(i)).cloned() else { return };
        STATE.with_borrow_mut(|state| {
            if let Some(s) = state {
                let checked = if checkbox { toggle(&mut s.spec.menu, &id) } else { None };
                (s.events)(TrayEvent::MenuClicked { id, checked });
            }
        });
    }

    fn run_commands(hwnd: HWND) {
        loop {
            let Some(command) = STATE.with_borrow(|s| s.as_ref().and_then(|s| s.commands.try_recv().ok())) else { return };
            match command {
                Command::Update(spec, image) => {
                    let icon = image.as_ref().and_then(make_icon);
                    let old = STATE.with_borrow_mut(|state| {
                        let s = state.as_mut()?;
                        s.spec = spec;
                        Some(std::mem::replace(&mut s.icon, icon))
                    });
                    let Some(old) = old else { return destroy_icon(icon) };
                    // The old icon goes once the shell shows the new one.
                    notify(hwnd, icon, &shown().map(|(_, t)| t).unwrap_or_default(), NIM_MODIFY);
                    destroy_icon(old);
                }
                Command::Remove => {
                    // SAFETY: this thread's own window; WM_DESTROY cleans up.
                    unsafe { DestroyWindow(hwnd) };
                    return;
                }
            }
        }
    }

    unsafe extern "system" fn window_proc(hwnd: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        match message {
            WM_TRAY => match lparam as u32 {
                WM_LBUTTONUP => STATE.with_borrow(|s| {
                    if let Some(s) = s {
                        (s.events)(TrayEvent::Clicked);
                    }
                }),
                WM_RBUTTONUP => show_menu(hwnd),
                _ => {}
            },
            WM_COMMANDS => run_commands(hwnd),
            // The window is top-level, so others can ask it to close, as
            // `taskkill` does: that quits the particle. The window itself
            // stays until Tray's drop, which waits for this thread.
            WM_CLOSE => STATE.with_borrow(|s| {
                if let Some(s) = s {
                    (s.events)(TrayEvent::CloseRequested);
                }
            }),
            // However the window goes, the icon goes and the thread ends, so
            // Tray's drop never waits on a thread that cannot quit.
            WM_DESTROY => {
                if let Some(s) = STATE.take() {
                    notify(hwnd, None, "", NIM_DELETE);
                    destroy_icon(s.icon);
                }
                // SAFETY: ends this thread's message loop.
                unsafe { PostQuitMessage(0) };
            }
            m if m != 0 && m == TASKBAR_CREATED.load(Ordering::Relaxed) => {
                if let Some((icon, tooltip)) = shown() {
                    notify(hwnd, icon, &tooltip, NIM_ADD);
                }
            }
            // SAFETY: the default handling for every other message.
            _ => return unsafe { DefWindowProcW(hwnd, message, wparam, lparam) },
        }
        0
    }

    /// The tray thread: a hidden window that receives the icon's messages.
    fn run(spec: Spec, image: Option<Rgba>, events: Box<dyn Fn(TrayEvent) + Send>, commands: Receiver<Command>, ready: Sender<Result<usize, Value>>) {
        // SAFETY: plain window calls on this thread's own window.
        unsafe {
            // The launcher is not DPI-aware, so Windows would tell this
            // thread that small icons are 16 pixels at every display scale
            // and stretch the icon and menu. Where this fails (before
            // Windows 10 1703), they stay stretched.
            SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            let class = wide("NeutronTray");
            let instance = GetModuleHandleW(null());
            let mut wc: WNDCLASSW = std::mem::zeroed();
            wc.lpfnWndProc = Some(window_proc);
            wc.hInstance = instance;
            wc.lpszClassName = class.as_ptr();
            // Fails harmlessly when an earlier tray registered the class.
            RegisterClassW(&wc);
            TASKBAR_CREATED.store(RegisterWindowMessageW(wide("TaskbarCreated").as_ptr()), Ordering::Relaxed);
            // A hidden top-level window rather than a message-only one, so
            // that it can take the foreground for the menu and receives the
            // TaskbarCreated broadcast.
            let hwnd = CreateWindowExW(0, class.as_ptr(), class.as_ptr(), WS_OVERLAPPED, 0, 0, 0, 0, null_mut(), null_mut(), instance, null());
            if hwnd.is_null() {
                let _ = ready.send(Err(protocol::error("unsupported", "cannot create the tray window")));
                return;
            }
            let icon = image.as_ref().and_then(make_icon);
            if !notify(hwnd, icon, &spec.tooltip, NIM_ADD) {
                destroy_icon(icon);
                DestroyWindow(hwnd);
                let _ = ready.send(Err(protocol::error("unsupported", "no notification area (Shell_NotifyIconW failed)")));
                return;
            }
            STATE.set(Some(State { icon, spec, events, commands }));
            let _ = ready.send(Ok(hwnd as usize));
            let mut msg: MSG = std::mem::zeroed();
            while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }

    pub struct Tray {
        /// The tray thread's window, as an integer because HWND is not Send.
        hwnd: usize,
        commands: Sender<Command>,
        thread: Option<JoinHandle<()>>,
    }

    impl Tray {
        pub fn new(_id: &str, _title: &str, spec: Spec, events: Box<dyn Fn(TrayEvent) + Send>) -> Result<Tray, Value> {
            let image = spec.icon_png.as_deref().map(decode_png).transpose()?;
            let (commands, queue) = mpsc::channel();
            let (ready, started) = mpsc::channel();
            let thread = std::thread::Builder::new()
                .name("neutron-tray".into())
                .spawn(move || run(spec, image, events, queue, ready))
                .map_err(|e| protocol::error("internal", e.to_string()))?;
            match started.recv() {
                Ok(Ok(hwnd)) => Ok(Tray { hwnd, commands, thread: Some(thread) }),
                Ok(Err(e)) => {
                    let _ = thread.join();
                    Err(e)
                }
                Err(_) => {
                    let _ = thread.join();
                    Err(protocol::error("internal", "the tray thread ended"))
                }
            }
        }

        pub fn update(&self, spec: Spec) -> Result<(), Value> {
            let image = spec.icon_png.as_deref().map(decode_png).transpose()?;
            self.send(Command::Update(spec, image));
            Ok(())
        }

        fn send(&self, command: Command) {
            if self.commands.send(command).is_ok() {
                // SAFETY: posting to a window; a stale handle just fails.
                unsafe { PostMessageW(self.hwnd as HWND, WM_COMMANDS, 0, 0) };
            }
        }
    }

    impl Drop for Tray {
        fn drop(&mut self) {
            self.send(Command::Remove);
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
mod imp {
    use super::{Spec, TrayEvent};
    use neutron_protocol as protocol;
    use serde_json::Value;

    pub struct Tray;

    impl Tray {
        pub fn new(_id: &str, _title: &str, _spec: Spec, _events: Box<dyn Fn(TrayEvent) + Send>) -> Result<Tray, Value> {
            Err(protocol::error("unsupported", "there is no tray on this OS"))
        }
        pub fn update(&self, _spec: Spec) -> Result<(), Value> {
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_bounds_menus() {
        let menu = json!([
            { "id": "open", "label": "Open" },
            { "type": "separator" },
            { "id": "mute", "label": "Mute", "type": "checkbox", "checked": true },
            { "label": "More", "submenu": [{ "id": "about", "label": "About", "enabled": false }] },
        ]);
        assert_eq!(
            parse_menu(&menu).unwrap(),
            vec![
                Item::Normal { id: "open".into(), label: "Open".into(), enabled: true },
                Item::Separator,
                Item::Checkbox { id: "mute".into(), label: "Mute".into(), enabled: true, checked: true },
                Item::Submenu { label: "More".into(), enabled: true, items: vec![Item::Normal { id: "about".into(), label: "About".into(), enabled: false }] },
            ]
        );
        for bad in [
            json!({}),
            json!([{ "label": "no id" }]),
            json!([{ "id": "x" }]),
            json!([{ "id": "x", "label": "x", "type": "radio" }]),
            json!([{ "id": "x", "label": "a" }, { "label": "More", "submenu": [{ "id": "x", "label": "b", "type": "checkbox" }] }]),
            json!([{ "label": "a", "submenu": [{ "label": "b", "submenu": [{ "label": "c", "submenu": [{ "label": "d", "submenu": [] }] }] }] }]),
            Value::Array(vec![json!({ "type": "separator" }); MAX_ITEMS + 1]),
        ] {
            assert!(parse_menu(&bad).is_err(), "{bad}");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn icons_scale_into_a_centered_square() {
        // 4x2: an opaque red left half, a right half of opaque blue and
        // transparent green pixels.
        let (r, b, t) = ([255, 0, 0, 255], [0, 0, 255, 255], [0, 255, 0, 0]);
        let rows = [[r, r, b, t], [r, r, t, b]];
        let icon = Rgba { width: 4, height: 2, pixels: rows.iter().flatten().flatten().copied().collect() };
        let out = bgra_square(&icon, 2);
        // Scaled to 2x1, centered in rows 0-1 at row 0 (offset (2 - 1) / 2).
        // Left: all red. Right: blue only (the green adds no color), at half
        // opacity. BGRA order.
        assert_eq!(out, vec![0, 0, 255, 255, 255, 0, 0, 127, 0, 0, 0, 0, 0, 0, 0, 0]);
        // Growing repeats pixels.
        let one = Rgba { width: 1, height: 1, pixels: vec![10, 20, 30, 255] };
        assert_eq!(bgra_square(&one, 2), [30, 20, 10, 255].repeat(4));
    }

    #[test]
    fn icons_must_be_pngs_inside_the_particle() {
        let dir = std::env::temp_dir().join(format!("neutron-tray-test-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("p")).unwrap();
        let header = |w: u32, h: u32| [&b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR"[..], &w.to_be_bytes(), &h.to_be_bytes(), b"rest"].concat();
        std::fs::write(dir.join("p/icon.png"), header(1024, 16)).unwrap();
        std::fs::write(dir.join("p/tall.png"), header(16, 1025)).unwrap();
        std::fs::write(dir.join("p/wide.png"), header(1025, 16)).unwrap();
        std::fs::write(dir.join("p/icon.txt"), b"text").unwrap();
        std::fs::write(dir.join("secret.png"), b"\x89PNG\r\n\x1a\n").unwrap();
        let p = dir.join("p");
        assert!(read_icon(&p, "icon.png").is_ok());
        for bad in ["icon.txt", "tall.png", "wide.png", "../secret.png", "/etc/passwd", "missing.png"] {
            assert!(read_icon(&p, bad).is_err(), "{bad}");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
