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
        let p = Particle::parse(dir, &text).map_err(|e| format!("{}: {e}", path.display()))?;
        // The lexical checks in parse do not see symlinks; resolve them and
        // require the content directory and backend entry to stay inside.
        let root = std::fs::canonicalize(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        let content = std::fs::canonicalize(&p.content).map_err(|e| format!("content {}: {e}", p.content.display()))?;
        if content == root || !content.starts_with(&root) || !content.is_dir() {
            return Err(format!("{}: content must be a directory inside the particle", path.display()));
        }
        if let Some(b) = &p.backend {
            let entry = std::fs::canonicalize(dir.join(&b.entry)).map_err(|e| format!("backend.entry {}: {e}", b.entry))?;
            if !entry.starts_with(&root) || !entry.is_file() {
                return Err(format!("{}: backend.entry must be a file inside the particle", path.display()));
            }
        }
        Ok(Particle { content, ..p })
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
        let allow_origins = raw.allow_origins.iter().map(|o| normalize_origin(o)).collect::<Result<Vec<_>, _>>()?;
        if let Some(url) = raw.window.as_ref().and_then(|w| w.url.as_deref()) {
            let allowed = url.starts_with("particle://app/")
                || allow_origins.iter().any(|o| url.strip_prefix(o.as_str()).is_some_and(|rest| rest.is_empty() || rest.starts_with('/')));
            if !allowed {
                return Err(format!("window.url {url:?} must be on particle://app/ or an allowOrigins origin"));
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
            allow_origins,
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

/// IDs become directory names, window classes, and AppUserModelIDs
/// ("Neutron.Particle." plus the ID, at most 128 characters), so keep them
/// to lowercase reverse-DNS that is the same on case-insensitive file
/// systems and never a reserved Windows device name.
pub fn valid_id(id: &str) -> bool {
    const RESERVED: &[&str] = &["con", "prn", "aux", "nul", "com1", "com2", "com3", "com4", "com5", "com6", "com7", "com8", "com9", "lpt1", "lpt2", "lpt3", "lpt4", "lpt5", "lpt6", "lpt7", "lpt8", "lpt9"];
    let parts: Vec<&str> = id.split('.').collect();
    parts.len() >= 2
        && id.len() <= 111
        && !RESERVED.contains(&parts[0])
        && parts.iter().all(|p| {
            p.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
                && p.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
        })
}

/// An allowOrigins entry as exactly `scheme://host[:port]`: https anywhere,
/// http only on loopback, no userinfo, path, query, or wildcard.
fn normalize_origin(origin: &str) -> Result<String, String> {
    let bad = || format!("allowOrigins entry {origin:?} must be https://host[:port], or http on localhost");
    let (scheme, rest) = origin.split_once("://").ok_or_else(bad)?;
    let authority = rest.strip_suffix('/').unwrap_or(rest).to_ascii_lowercase();
    if authority.is_empty() || authority.contains(['/', '?', '#', '@', '*', '\\', ' ']) {
        return Err(bad());
    }
    // An IPv6 host is bracketed; a port follows the host after ':'.
    let (host, port) = match authority.strip_prefix('[') {
        Some(v6) => {
            let (inner, after) = v6.split_once(']').ok_or_else(bad)?;
            (&authority[..inner.len() + 2], after.strip_prefix(':').or(if after.is_empty() { None } else { Some("") }))
        }
        None => match authority.split_once(':') {
            Some((h, p)) => (h, Some(p)),
            None => (authority.as_str(), None),
        },
    };
    if let Some(p) = port {
        if p.parse::<u16>().is_err() {
            return Err(bad());
        }
    }
    let host_ok = host.split('.').all(|l| !l.is_empty() && l.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'))
        || host == "[::1]";
    match scheme {
        "https" if host_ok => {}
        "http" if ["localhost", "127.0.0.1", "[::1]"].contains(&host) => {}
        _ => return Err(bad()),
    }
    Ok(format!("{scheme}://{authority}"))
}

fn relative_inside(dir: &Path, rel: &str, field: &str) -> Result<PathBuf, String> {
    let p = Path::new(rel);
    if rel.is_empty() || p.is_absolute() || p.components().any(|c| !matches!(c, std::path::Component::Normal(_))) {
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
    fn normalizes_allowed_origins_and_window_urls() {
        let p = |extra: &str| Particle::parse(Path::new("/p"), &format!(r#"{{ "id": "com.example.a", "name": "A", "version": "1", "engine": {{ "chromium": "*" }} {extra} }}"#));
        let ok = p(r#", "allowOrigins": ["https://App.Example.com/", "http://localhost:5173", "http://[::1]:8080"], "window": { "url": "https://app.example.com/start" }"#).unwrap();
        assert_eq!(ok.allow_origins, ["https://app.example.com", "http://localhost:5173", "http://[::1]:8080"]);
        assert!(p(r#", "window": { "url": "particle://app/index.html" }"#).is_ok());
    }

    #[test]
    fn load_refuses_content_symlinked_outside() {
        let dir = std::env::temp_dir().join(format!("neutron-particle-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("p")).unwrap();
        std::fs::create_dir_all(dir.join("outside")).unwrap();
        std::fs::write(dir.join("p/particle.json"), r#"{ "id": "com.example.a", "name": "A", "version": "1", "engine": { "chromium": "*" } }"#).unwrap();
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(dir.join("outside"), dir.join("p/app")).unwrap();
            assert!(Particle::load(&dir.join("p")).is_err());
            std::fs::remove_file(dir.join("p/app")).unwrap();
        }
        std::fs::create_dir(dir.join("p/app")).unwrap();
        assert!(Particle::load(&dir.join("p")).is_ok());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn rejects_unsafe_values() {
        let base = |extra: &str| format!(r#"{{ "id": "com.example.a", "name": "A", "version": "1", "engine": {{ "chromium": "*" }} {extra} }}"#);
        for bad in [
            r#", "content": "../outside""#,
            r#", "content": "/etc""#,
            r#", "backend": { "runtime": "node@*", "entry": "../x.js" }"#,
            r#", "allowOrigins": ["http://evil.example"]"#,
            r#", "allowOrigins": ["http://localhost.evil.example"]"#,
            r#", "allowOrigins": ["http://127.0.0.1.evil.example"]"#,
            r#", "allowOrigins": ["http://localhost@evil.example"]"#,
            r#", "allowOrigins": ["https://sites.example.com/view/mine"]"#,
            r#", "allowOrigins": ["https://*"]"#,
            r#", "allowOrigins": ["https://"]"#,
            r#", "allowOrigins": ["https://a.example:99999"]"#,
            r#", "content": """#,
            r#", "window": { "url": "file:///etc/passwd" }"#,
            r#", "window": { "url": "chrome://settings" }"#,
            r#", "allowOrigins": ["https://a.example"], "window": { "url": "https://a.example.evil/" }"#,
            r#", "typo": true"#,
        ] {
            assert!(Particle::parse(Path::new("/p"), &base(bad)).is_err(), "{bad} should be rejected");
        }
        let id = |id: &str| Particle::parse(Path::new("/p"), &base("").replace("com.example.a", id));
        assert!(id("com.example.a").is_ok());
        let long = format!("com.{}", "a".repeat(108));
        assert!(id(&long[..111]).is_ok() && id(&format!("{long}x")).is_err());
        for bad in ["noDots", "com..x", "com.example/../x", "com.ex ample", "Com.Example.A", "con.aux", "-x.-y"] {
            assert!(id(bad).is_err(), "{bad} should be rejected");
        }
    }
}
