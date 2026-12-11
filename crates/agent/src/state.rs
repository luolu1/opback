//! Mutable agent state persisted between restarts.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use time::OffsetDateTime;

/// An RFC3339-encoded timestamp, matching Go's `time.Time` JSON form.
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
struct Rfc3339(#[serde(with = "time::serde::rfc3339")] OffsetDateTime);

impl Default for Rfc3339 {
    fn default() -> Self {
        Rfc3339(opback_types::zero_time())
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct State {
    #[serde(default)]
    node_id: String,
    #[serde(default)]
    token: String,
    /// Job ID -> timestamp of the last run.
    #[serde(default, deserialize_with = "de_last_run")]
    last_run: HashMap<String, Rfc3339>,
}

/// Tolerates a JSON `null` for `last_run` (Go unmarshals it to a nil map).
fn de_last_run<'de, D>(d: D) -> Result<HashMap<String, Rfc3339>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let opt = Option::<HashMap<String, Rfc3339>>::deserialize(d)?;
    Ok(opt.unwrap_or_default())
}

/// A concurrency-safe wrapper around the persisted state document.
pub struct StateStore {
    path: PathBuf,
    inner: Mutex<State>,
}

impl StateStore {
    /// Loads (or initialises) the state file under `dir`.
    pub fn load(dir: &str) -> Result<Self, String> {
        fs::create_dir_all(dir).map_err(|e| format!("创建状态目录失败: {}", e))?;
        let path = Path::new(dir).join("state.json");
        let mut state = State::default();
        if let Ok(raw) = fs::read(&path) {
            if !raw.is_empty() {
                state = serde_json::from_slice(&raw).map_err(|e| format!("解析状态文件失败: {}", e))?;
            }
        }
        Ok(Self { path, inner: Mutex::new(state) })
    }

    fn save_locked(&self, s: &State) -> Result<(), String> {
        let raw = serde_json::to_vec_pretty(s).map_err(|e| e.to_string())?;
        let tmp = self.path.with_extension("json.tmp");
        fs::write(&tmp, raw).map_err(|e| format!("写入状态文件失败: {}", e))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
        }
        fs::rename(&tmp, &self.path).map_err(|e| format!("保存状态文件失败: {}", e))
    }

    /// Returns the persisted node id and token.
    pub fn credentials(&self) -> (String, String) {
        let g = self.inner.lock().unwrap();
        (g.node_id.clone(), g.token.clone())
    }

    /// Persists new credentials.
    pub fn set_credentials(&self, node_id: &str, token: &str) -> Result<(), String> {
        let mut g = self.inner.lock().unwrap();
        g.node_id = node_id.to_string();
        g.token = token.to_string();
        self.save_locked(&g)
    }

    /// Forgets the credentials (the next cycle re-registers).
    pub fn clear_credentials(&self) -> Result<(), String> {
        self.set_credentials("", "")
    }

    /// Returns the last-run time for a job, if any.
    pub fn last_run(&self, job_id: &str) -> Option<OffsetDateTime> {
        self.inner.lock().unwrap().last_run.get(job_id).map(|t| t.0)
    }

    /// Records a job's last-run time (best effort, like the Go implementation).
    pub fn set_last_run(&self, job_id: &str, t: OffsetDateTime) {
        let mut g = self.inner.lock().unwrap();
        g.last_run.insert(job_id.to_string(), Rfc3339(t));
        let _ = self.save_locked(&g);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmpdir(name: &str) -> String {
        let d = std::env::temp_dir().join(format!("opback-agent-state-{}", name));
        let _ = fs::remove_dir_all(&d);
        d.to_string_lossy().to_string()
    }

    #[test]
    fn roundtrip_credentials_and_last_run() {
        let dir = tmpdir("roundtrip");
        let st = StateStore::load(&dir).unwrap();
        assert_eq!(st.credentials(), (String::new(), String::new()));
        st.set_credentials("node_1", "secret").unwrap();
        let t = time::macros::datetime!(2026-01-02 03:04:05 UTC);
        st.set_last_run("job_1", t);

        let st2 = StateStore::load(&dir).unwrap();
        assert_eq!(st2.credentials(), ("node_1".to_string(), "secret".to_string()));
        assert_eq!(st2.last_run("job_1"), Some(t));
        assert_eq!(st2.last_run("job_x"), None);

        // File uses Go-compatible RFC3339 strings.
        let raw = fs::read_to_string(std::path::Path::new(&dir).join("state.json")).unwrap();
        assert!(raw.contains("\"2026-01-02T03:04:05Z\""));
        st2.clear_credentials().unwrap();
        assert_eq!(st2.credentials(), (String::new(), String::new()));
    }

    #[test]
    fn null_last_run_is_tolerated() {
        let dir = tmpdir("nullmap");
        fs::create_dir_all(&dir).unwrap();
        fs::write(std::path::Path::new(&dir).join("state.json"),
            r#"{"node_id":"n","token":"t","last_run":null}"#).unwrap();
        let st = StateStore::load(&dir).unwrap();
        assert_eq!(st.credentials(), ("n".to_string(), "t".to_string()));
        assert_eq!(st.last_run("x"), None);
    }
}
