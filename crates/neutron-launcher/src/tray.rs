//! The particle's tray icon (`tray.set`, `tray.remove`; see
//! docs/backend-api.md). The tray belongs to the OS, not the engine, so the
//! launcher owns it and it works with every core.
//!
//! Linux uses the StatusNotifierItem D-Bus protocol, which KDE, GNOME with
//! the AppIndicator extension, and most other desktops show. macOS and
//! Windows return `unsupported` for now.

use neutron_protocol as protocol;
use serde_json::{json, Value};
use std::path::Path;

/// Most items in a menu, counting submenus.
const MAX_ITEMS: usize = 256;
const MAX_DEPTH: usize = 4;

/// A menu item as `tray.set` receives it.
// Read only by the Linux tray so far.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
#[derive(Debug, Clone, PartialEq)]
pub enum Item {
    Normal { id: String, label: String, enabled: bool },
    Checkbox { id: String, label: String, enabled: bool, checked: bool },
    Separator,
    Submenu { label: String, enabled: bool, items: Vec<Item> },
}

/// Parses and checks a `menu` array. Items need a string `id` (except
/// separators and submenus) and a `label`.
pub fn parse_menu(menu: &Value) -> Result<Vec<Item>, Value> {
    let mut count = 0;
    parse_items(menu, 1, &mut count)
}

fn parse_items(menu: &Value, depth: usize, count: &mut usize) -> Result<Vec<Item>, Value> {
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
            out.push(Item::Submenu { label, enabled, items: parse_items(sub, depth + 1, count)? });
            continue;
        }
        let id = item["id"].as_str().filter(|s| !s.is_empty() && s.len() <= 128).ok_or_else(|| bad(format!("menu item {label:?} needs an id")))?.to_owned();
        out.push(match kind {
            "normal" => Item::Normal { id, label, enabled },
            "checkbox" => Item::Checkbox { id, label, enabled, checked: item["checked"].as_bool().unwrap_or(false) },
            other => return Err(bad(format!("unknown menu item type {other:?}"))),
        });
    }
    Ok(out)
}

/// What the tray reports to the launcher's event loop.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
#[derive(Debug, Clone, PartialEq)]
pub enum TrayEvent {
    /// The icon was activated (usually a left click).
    Clicked,
    /// A menu item was chosen. `checked` is the checkbox's new state.
    MenuClicked { id: String, checked: Option<bool> },
}

impl TrayEvent {
    pub fn to_message(&self) -> (String, Value) {
        match self {
            TrayEvent::Clicked => ("tray.clicked".into(), json!({})),
            TrayEvent::MenuClicked { id, checked: None } => ("tray.menuClicked".into(), json!({ "id": id })),
            TrayEvent::MenuClicked { id, checked: Some(c) } => ("tray.menuClicked".into(), json!({ "id": id, "checked": c })),
        }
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
    if bytes.len() > 1 << 20 || !bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Err(bad(format!("icon {rel:?} must be a PNG of at most 1 MiB")));
    }
    Ok(bytes)
}

/// The parsed `tray.set` parameters.
// Read only by the Linux tray so far.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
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

pub use imp::Tray;

#[cfg(target_os = "linux")]
mod imp {
    use super::{Item, Spec, TrayEvent};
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
    fn pixmap(png_bytes: &[u8]) -> Result<ksni::Icon, String> {
        let mut decoder = png::Decoder::new(std::io::Cursor::new(png_bytes));
        decoder.set_transformations(png::Transformations::normalize_to_color8() | png::Transformations::ALPHA);
        let mut reader = decoder.read_info().map_err(|e| e.to_string())?;
        let mut buf = vec![0; reader.output_buffer_size().ok_or("icon too large")?];
        let frame = reader.next_frame(&mut buf).map_err(|e| e.to_string())?;
        if frame.width > 1024 || frame.height > 1024 {
            return Err("icon is larger than 1024x1024".into());
        }
        let rgba: Vec<u8> = match frame.color_type {
            png::ColorType::Rgba => buf[..frame.buffer_size()].to_vec(),
            png::ColorType::GrayscaleAlpha => buf[..frame.buffer_size()].chunks(2).flat_map(|p| [p[0], p[0], p[0], p[1]]).collect(),
            other => return Err(format!("unexpected PNG color type {other:?}")),
        };
        let data = rgba.chunks(4).flat_map(|p| [p[3], p[0], p[1], p[2]]).collect();
        Ok(ksni::Icon { width: frame.width as i32, height: frame.height as i32, data })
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

    /// Flips a checkbox, as a native menu does, and returns its new state.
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
                Some(png) => vec![pixmap(png).map_err(|e| protocol::error("bad_params", format!("icon: {e}")))?],
                None => Vec::new(),
            };
            let sni = Sni { id: id.to_owned(), title: title.to_owned(), spec, pixmap, events };
            sni.spawn().map(Tray).map_err(|e| protocol::error("unsupported", format!("no system tray: {e}")))
        }

        pub fn update(&self, spec: Spec) -> Result<(), Value> {
            let pixmap = match &spec.icon_png {
                Some(png) => vec![pixmap(png).map_err(|e| protocol::error("bad_params", format!("icon: {e}")))?],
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

#[cfg(not(target_os = "linux"))]
mod imp {
    use super::{Spec, TrayEvent};
    use neutron_protocol as protocol;
    use serde_json::Value;

    pub struct Tray;

    impl Tray {
        pub fn new(_id: &str, _title: &str, _spec: Spec, _events: Box<dyn Fn(TrayEvent) + Send>) -> Result<Tray, Value> {
            Err(protocol::error("unsupported", "the tray is only implemented on Linux so far"))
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
            json!([{ "label": "a", "submenu": [{ "label": "b", "submenu": [{ "label": "c", "submenu": [{ "label": "d", "submenu": [] }] }] }] }]),
            Value::Array(vec![json!({ "type": "separator" }); MAX_ITEMS + 1]),
        ] {
            assert!(parse_menu(&bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn icons_must_be_pngs_inside_the_particle() {
        let dir = std::env::temp_dir().join(format!("neutron-tray-test-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("p")).unwrap();
        std::fs::write(dir.join("p/icon.png"), b"\x89PNG\r\n\x1a\nrest").unwrap();
        std::fs::write(dir.join("p/icon.txt"), b"text").unwrap();
        std::fs::write(dir.join("secret.png"), b"\x89PNG\r\n\x1a\n").unwrap();
        let p = dir.join("p");
        assert!(read_icon(&p, "icon.png").is_ok());
        for bad in ["icon.txt", "../secret.png", "/etc/passwd", "missing.png"] {
            assert!(read_icon(&p, bad).is_err(), "{bad}");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
