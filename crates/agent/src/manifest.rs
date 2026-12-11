//! The per-job incremental index.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::sync::Mutex;

/// Records the size and modification time of the last successful upload of a
/// file, keyed by its path relative to the source root.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize)]
pub struct ManifestEntry {
    pub size: i64,
    /// Unix seconds
    pub mtime: i64,
}

/// Lets the agent skip files that have not changed since the previous
/// successful run.
pub struct Manifest {
    path: PathBuf,
    inner: Mutex<(HashMap<String, ManifestEntry>, bool)>,
}

impl Manifest {
    /// Loads the manifest for `job_id`, treating a corrupt file as empty.
    pub fn load(state_dir: &str, job_id: &str) -> Result<Self, String> {
        let dir = PathBuf::from(state_dir).join("manifests");
        fs::create_dir_all(&dir).map_err(|e| format!("创建增量索引目录失败: {}", e))?;
        let path = dir.join(format!("{}.json", job_id));
        let mut entries = HashMap::new();
        if let Ok(raw) = fs::read(&path) {
            if !raw.is_empty() {
                if let Ok(m) = serde_json::from_slice::<HashMap<String, ManifestEntry>>(&raw) {
                    entries = m;
                }
            }
        }
        Ok(Self { path, inner: Mutex::new((entries, false)) })
    }

    /// An in-memory manifest for tests or when loading failed.
    pub fn empty(state_dir: &str, job_id: &str) -> Self {
        let dir = PathBuf::from(state_dir).join("manifests");
        Self { path: dir.join(format!("{}.json", job_id)), inner: Mutex::new((HashMap::new(), false)) }
    }

    /// Reports whether `rel` is unchanged relative to the manifest.
    pub fn matches(&self, rel: &str, size: i64, mtime: i64) -> bool {
        let g = self.inner.lock().unwrap();
        matches!(g.0.get(rel), Some(e) if e.size == size && e.mtime == mtime)
    }

    /// Records a successful upload.
    pub fn set(&self, rel: &str, size: i64, mtime: i64) {
        let mut g = self.inner.lock().unwrap();
        g.0.insert(rel.to_string(), ManifestEntry { size, mtime });
        g.1 = true;
    }

    /// Persists the manifest if it changed.
    pub fn save(&self) -> Result<(), String> {
        let mut g = self.inner.lock().unwrap();
        if !g.1 {
            return Ok(());
        }
        let raw = serde_json::to_vec(&g.0).map_err(|e| e.to_string())?;
        let tmp = self.path.with_extension("json.tmp");
        fs::write(&tmp, raw).map_err(|e| format!("写入增量索引失败: {}", e))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
        }
        fs::rename(&tmp, &self.path).map_err(|e| format!("保存增量索引失败: {}", e))?;
        g.1 = false;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manifest_roundtrip_and_dirty_logic() {
        let dir = std::env::temp_dir().join("opback-agent-manifest");
        let _ = fs::remove_dir_all(&dir);
        let dir = dir.to_string_lossy().to_string();
        let m = Manifest::load(&dir, "job_1").unwrap();
        assert!(!m.matches("a.txt", 3, 100));
        m.set("a.txt", 3, 100);
        assert!(m.matches("a.txt", 3, 100));
        assert!(!m.matches("a.txt", 4, 100));
        m.save().unwrap();
        let m2 = Manifest::load(&dir, "job_1").unwrap();
        assert!(m2.matches("a.txt", 3, 100));
        // Compact JSON (no indentation) like Go's json.Marshal.
        let raw = fs::read_to_string(std::path::Path::new(&dir).join("manifests/job_1.json")).unwrap();
        assert_eq!(raw, r#"{"a.txt":{"size":3,"mtime":100}}"#);
    }

    #[test]
    fn corrupt_manifest_is_empty() {
        let dir = std::env::temp_dir().join("opback-agent-manifest-corrupt");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("manifests")).unwrap();
        fs::write(dir.join("manifests/j.json"), b"{not json").unwrap();
        let m = Manifest::load(&dir.to_string_lossy(), "j").unwrap();
        assert!(!m.matches("a", 1, 1));
    }
}
