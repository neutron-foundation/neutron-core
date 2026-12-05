//! `particle.json`, the particle manifest. See `docs/particle.md`.

use neutron_manager::{parse_requirements, EngineRequirement};
use serde::Deserialize;
use serde_json::{Map, Value};
use std::path::{Path, PathBuf};

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Raw {
    id: String,
    name: String,
    version: String,
    engine: Map<String, Value>,
    #[serde(default)]
    requires: Vec<String>,
    #[serde(default = "default_content")]
    content: String,
    #[serde(default)]
    allow_origins: Vec<String>,
    #[serde(default)]
    window: Option<WindowSpec>,
    #[serde(default)]
    backend: Option<BackendSpec>,
    #[serde(default)]
    permissions: Vec<String>,
}

fn default_content() -> String {
    "app".into()
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WindowSpec {
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub width: Option<u32>,
    #[serde(default)]
    pub height: Option<u32>,
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BackendSpec {
    /// A runtime core requirement, such as `"node@^24"`.
    pub runtime: String,
    /// Script the runtime runs, relative to the particle directory.
    pub entry: String,
}

#[derive(Debug, Clone)]
pub struct Particle {
    pub dir: PathBuf,
    pub id: String,
    pub name: String,
    pub version: String,
    pub engines: Vec<EngineRequirement>,
    pub requires: Vec<String>,
    pub content: PathBuf,
    pub allow_origins: Vec<String>,
    pub window: WindowSpec,
    pub backend: Option<BackendSpec>,
    pub permissions: Vec<String>,
}

impl Particle {
    pub fn load(dir: &Path) -> Result<Particle, String> {
        let path = dir.join("particle.json");
        let text = std::fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        Particle::parse(dir, &text).map_err(|e| format!("{}: {e}", path.display()))
    }

    pub fn parse(dir: &Path, text: &str) -> Result<Particle, String> {
        let raw: Raw = serde_json::from_str(text).map_err(|e| e.to_string())?;
        if !valid_id(&raw.id) {
            return Err(format!("id {:?} must be a reverse-DNS name such as com.example.app", raw.id));
        }
        let content = relative_inside(dir, &raw.content, "content")?;
        if let Some(b) = &raw.backend {
            relative_inside(dir, &b.entry, "backend.entry")?;
        }
        for origin in &raw.allow_origins {
            if !(origin.starts_with("https://") || origin.starts_with("http://127.0.0.1") || origin.starts_with("http://localhost")) {
                return Err(format!("allowOrigins entry {origin:?} must be https, or http on localhost"));
            }
        }
        Ok(Particle {
            dir: dir.to_path_buf(),
            id: raw.id,
            name: raw.name,
            version: raw.version,
            engines: parse_requirements(&raw.engine)?,
            requires: raw.requires,
            content,
            allow_origins: raw.allow_origins,
            window: raw.window.unwrap_or(WindowSpec { url: None, title: None, width: None, height: None }),
            backend: raw.backend,
            permissions: raw.permissions,
        })
    }

    /// The particle's own user-data directory. `NEUTRON_DATA` overrides the
    /// per-OS default.
    pub fn profile_dir(&self) -> PathBuf {
        data_dir().join("particles").join(&self.id).join("profile")
    }
}

pub fn data_dir() -> PathBuf {
    if let Some(d) = std::env::var_os("NEUTRON_DATA") {
        return PathBuf::from(d);
    }
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
    if cfg!(target_os = "macos") {
        home.join("Library/Application Support/Neutron")
    } else if cfg!(windows) {
        std::env::var_os("LOCALAPPDATA").map(PathBuf::from).unwrap_or(home).join("Neutron")
    } else {
        std::env::var_os("XDG_DATA_HOME").map(PathBuf::from).unwrap_or_else(|| home.join(".local/share")).join("neutron")
    }
}

/// IDs become directory names, window classes, and AppUserModelIDs, so keep
/// them to a safe reverse-DNS form.
fn valid_id(id: &str) -> bool {
    let parts: Vec<&str> = id.split('.').collect();
    parts.len() >= 2
        && id.len() <= 128
        && parts.iter().all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'))
}

fn relative_inside(dir: &Path, rel: &str, field: &str) -> Result<PathBuf, String> {
    let p = Path::new(rel);
    if p.is_absolute() || p.components().any(|c| !matches!(c, std::path::Component::Normal(_) | std::path::Component::CurDir)) {
        return Err(format!("{field} must be a relative path inside the particle"));
    }
    Ok(dir.join(p))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_a_full_manifest() {
        let p = Particle::parse(
            Path::new("/p"),
            r#"{ "id": "com.example.chat", "name": "Chat", "version": "1.0.0",
                 "engine": { "chromium": "^156", "system": "*" }, "requires": ["dialog"],
                 "backend": { "runtime": "node@^24", "entry": "main.js" },
                 "window": { "title": "Chat", "width": 1000 } }"#,
        )
        .unwrap();
        assert_eq!(p.engines.iter().map(|e| e.engine.as_str()).collect::<Vec<_>>(), ["chromium", "system"]);
        assert_eq!(p.content, Path::new("/p/app"));
        assert_eq!(p.window.width, Some(1000));
    }

    #[test]
    fn rejects_unsafe_values() {
        let base = |extra: &str| format!(r#"{{ "id": "com.example.a", "name": "A", "version": "1", "engine": {{ "chromium": "*" }} {extra} }}"#);
        for bad in [
            r#", "content": "../outside""#,
            r#", "content": "/etc""#,
            r#", "backend": { "runtime": "node@*", "entry": "../x.js" }"#,
            r#", "allowOrigins": ["http://evil.example"]"#,
            r#", "typo": true"#,
        ] {
            assert!(Particle::parse(Path::new("/p"), &base(bad)).is_err(), "{bad} should be rejected");
        }
        let id = |id: &str| Particle::parse(Path::new("/p"), &base("").replace("com.example.a", id));
        assert!(id("com.example.a").is_ok());
        for bad in ["noDots", "com..x", "com.example/../x", "com.ex ample"] {
            assert!(id(bad).is_err(), "{bad} should be rejected");
        }
    }
}
