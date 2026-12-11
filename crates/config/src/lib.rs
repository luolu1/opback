//! File-based panel configuration.
//!
//! The front-end (web UI + admin API) and the agent-facing API can be bound
//! to separate host/port pairs. A minimal config looks like:
//!
//! ```json
//! {
//!   "web":   { "host": "0.0.0.0", "port": 8080 },
//!   "agent": { "host": "0.0.0.0", "port": 8081 }
//! }
//! ```
//!
//! Unknown fields are rejected (matching Go's `DisallowUnknownFields`) so
//! typos fail loudly.

use serde::{Deserialize, Serialize};
use std::fs;
use std::path::Path;

/// A host/port pair. An empty Host means "all interfaces".
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Listen {
    #[serde(default)]
    pub host: String,
    #[serde(default)]
    pub port: i64,
}

impl Listen {
    /// Renders the listen address in the form accepted by a TCP listener.
    /// Returns `None` when the pair is unset (both host and port zero), so
    /// callers can fall back to defaults.
    pub fn addr(&self) -> Option<String> {
        let host = self.host.trim();
        if host.is_empty() && self.port == 0 {
            return None;
        }
        if self.port < 0 || self.port > 65535 {
            return None;
        }
        if host.is_empty() {
            return Some(format!(":{}", self.port));
        }
        Some(format!("{}:{}", host, self.port))
    }
}

/// Optional bootstrap OpenList credentials.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenList {
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub password: String,
}

/// The on-disk panel configuration. Zero values mean "not set" so the caller
/// can layer a config file underneath CLI flags and environment variables.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// The front-end listener (web UI + admin API).
    #[serde(default)]
    pub web: Listen,
    /// The back-end listener (agent register/sync + installer).
    #[serde(default)]
    pub agent: Listen,

    #[serde(default)]
    pub data_dir: String,
    #[serde(default)]
    pub agent_dir: String,

    /// The base URL agents should use to reach the agent listener (e.g.
    /// https://agent.example.com). When empty the panel derives it from the
    /// incoming request host plus the configured agent port.
    #[serde(default)]
    pub agent_public_url: String,

    /// Extra origins allowed to call the admin API. Useful when the panel
    /// sits behind a reverse proxy whose Host differs from the public Origin.
    #[serde(default)]
    pub trusted_origins: Vec<String>,

    /// Forces the Secure attribute on the session cookie. It is enabled
    /// automatically when TLS is configured.
    #[serde(default)]
    pub cookie_secure: bool,

    /// When both fields are set, serves the web listener over HTTPS.
    #[serde(default)]
    pub tls_cert: String,
    #[serde(default)]
    pub tls_key: String,

    /// The shared secret agents must present when registering. An empty
    /// value allows open registration (the panel logs a warning).
    #[serde(default)]
    pub enroll_token: String,

    /// Optional bootstrap OpenList credentials.
    #[serde(default)]
    pub openlist: OpenList,
}

/// An error produced while loading a configuration file.
#[derive(Debug)]
pub struct LoadError {
    path: String,
    kind: LoadErrorKind,
}

#[derive(Debug)]
enum LoadErrorKind {
    /// The file exists but could not be read.
    Read(std::io::Error),
    /// The file is not valid JSON (or uses unknown fields).
    Parse(String),
}

impl std::fmt::Display for LoadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.kind {
            LoadErrorKind::Read(e) => write!(f, "读取配置文件 {} 失败: {}", self.path, e),
            LoadErrorKind::Parse(e) => write!(f, "解析配置文件 {} 失败: {}", self.path, e),
        }
    }
}

impl std::error::Error for LoadError {}

/// Reads a JSON config file on top of the supplied base (typically the
/// built-in defaults). A missing or empty file is not an error: the base is
/// returned unchanged.
pub fn load(path: &str, base: Config) -> Result<Config, LoadError> {
    let mut cfg = base;
    if path.trim().is_empty() {
        return Ok(cfg);
    }
    let raw = match fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(cfg),
        Err(e) => {
            return Err(LoadError { path: path.to_string(), kind: LoadErrorKind::Read(e) });
        }
    };
    if raw.trim().is_empty() {
        return Ok(cfg);
    }
    let parsed: Config = serde_json::from_str(&raw).map_err(|e| LoadError {
        path: path.to_string(),
        kind: LoadErrorKind::Parse(e.to_string()),
    })?;
    cfg = parsed;
    Ok(cfg)
}

/// Shorthand for [`load`] with a `&Path` argument.
pub fn load_path(path: &Path, base: Config) -> Result<Config, LoadError> {
    load(&path.to_string_lossy(), base)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn listen_addr_variants() {
        assert_eq!(Listen::default().addr(), None);
        assert_eq!(Listen { host: "0.0.0.0".into(), port: 8080 }.addr().as_deref(), Some("0.0.0.0:8080"));
        assert_eq!(Listen { host: "".into(), port: 8080 }.addr().as_deref(), Some(":8080"));
        assert_eq!(Listen { host: "h".into(), port: 0 }.addr().as_deref(), Some("h:0"));
        assert_eq!(Listen { host: "h".into(), port: -1 }.addr(), None);
        assert_eq!(Listen { host: "h".into(), port: 70000 }.addr(), None);
    }

    #[test]
    fn missing_file_returns_base() {
        let base = Config { data_dir: "/x".into(), ..Default::default() };
        let cfg = load("/definitely/not/here.json", base).unwrap();
        assert_eq!(cfg.data_dir, "/x");
    }

    #[test]
    fn empty_file_returns_base() {
        let dir = std::env::temp_dir().join("opback-config-test-empty");
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("cfg.json");
        std::fs::write(&p, "   \n").unwrap();
        let cfg = load_path(&p, Config::default()).unwrap();
        assert_eq!(cfg, Config::default());
    }

    #[test]
    fn parses_full_document() {
        let dir = std::env::temp_dir().join("opback-config-test-full");
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("cfg.json");
        std::fs::write(
            &p,
            r#"{
              "web": { "host": "127.0.0.1", "port": 9000 },
              "agent": { "host": "127.0.0.1", "port": 9001 },
              "data_dir": "/data",
              "agent_dir": "/app/bin",
              "agent_public_url": "https://ag.example.com",
              "trusted_origins": ["https://p.example.com"],
              "cookie_secure": true,
              "tls_cert": "/c.pem", "tls_key": "/k.pem",
              "enroll_token": "t0k",
              "openlist": { "url": "http://ol", "username": "u", "password": "p" }
            }"#,
        )
        .unwrap();
        let cfg = load_path(&p, Config::default()).unwrap();
        assert_eq!(cfg.web.addr().as_deref(), Some("127.0.0.1:9000"));
        assert_eq!(cfg.agent.port, 9001);
        assert_eq!(cfg.agent_public_url, "https://ag.example.com");
        assert!(cfg.cookie_secure);
        assert_eq!(cfg.openlist.url, "http://ol");
    }

    #[test]
    fn unknown_fields_are_rejected() {
        let err = serde_json::from_str::<Config>(r#"{ "webb": {} }"#);
        assert!(err.is_err());
        let dir = std::env::temp_dir().join("opback-config-test-unknown");
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("cfg.json");
        std::fs::write(&p, r#"{ "webb": {} }"#).unwrap();
        assert!(load_path(&p, Config::default()).is_err());
    }
}
