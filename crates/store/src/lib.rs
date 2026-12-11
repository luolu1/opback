//! JSON document store backing the opback panel.
//!
//! All state lives in a single JSON file that is rewritten atomically, which is
//! plenty for the scale a self-hosted backup panel operates at. The on-disk
//! format is byte-compatible with the previous Go implementation.

use hmac::{Hmac, Mac};
use opback_types::{Node, Notification, OpenList, Run};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use subtle::ConstantTimeEq;
use time::OffsetDateTime;

use crate::settings::Settings;

pub mod settings;

/// Work factor for new password hashes. It is stored alongside each hash so
/// it can be raised without breaking existing logins.
const PBKDF2_ITERATIONS: u32 = 210_000;
/// Upper bound on retained notifications.
const MAX_NOTIFICATIONS: usize = 500;

/// Errors returned by store operations.
#[derive(Debug)]
pub enum StoreError {
    /// The requested entity does not exist.
    NotFound,
    /// The caller tried to create an entity whose unique key is taken.
    Conflict(String),
    Io(std::io::Error),
    Json(serde_json::Error),
}

impl std::fmt::Display for StoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StoreError::NotFound => write!(f, "not found"),
            StoreError::Conflict(m) => write!(f, "already exists: {}", m),
            StoreError::Io(e) => write!(f, "{}", e),
            StoreError::Json(e) => write!(f, "{}", e),
        }
    }
}

impl std::error::Error for StoreError {}

impl From<std::io::Error> for StoreError {
    fn from(e: std::io::Error) -> Self {
        StoreError::Io(e)
    }
}

impl From<serde_json::Error> for StoreError {
    fn from(e: serde_json::Error) -> Self {
        StoreError::Json(e)
    }
}

/// The persisted document. Go's encoding/json writes `null` for nil slices,
/// so every list field tolerates null on load.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Data {
    #[serde(default, deserialize_with = "de_vec_null")]
    nodes: Vec<Node>,
    #[serde(default, deserialize_with = "de_vec_null")]
    jobs: Vec<opback_types::Job>,
    #[serde(default, deserialize_with = "de_vec_null")]
    runs: Vec<Run>,
    #[serde(default, skip_serializing_if = "Vec::is_empty", deserialize_with = "de_vec_null")]
    openlists: Vec<OpenList>,
    #[serde(default, skip_serializing_if = "Vec::is_empty", deserialize_with = "de_vec_null")]
    notifications: Vec<Notification>,
    #[serde(default)]
    settings: Settings,
}

/// Accepts both a sequence and JSON null.
fn de_vec_null<'de, D, T>(d: D) -> Result<Vec<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::Deserialize<'de>,
{
    Ok(Option::<Vec<T>>::deserialize(d)?.unwrap_or_default())
}

/// A concurrency-safe JSON document store.
pub struct Store {
    path: PathBuf,
    data: Mutex<Data>,
}

/// Loads (or initialises) the store at `path`.
pub fn open(path: &Path) -> Result<Store, StoreError> {
    let data = match fs::read(path) {
        Ok(raw) if !raw.is_empty() => serde_json::from_slice::<Data>(&raw)?,
        Ok(_) => Data::default(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Data::default(),
        Err(e) => return Err(e.into()),
    };

    let store = Store { path: path.to_path_buf(), data: Mutex::new(data) };
    store.init_settings()?;
    Ok(store)
}

impl Store {
    /// Writes the document atomically. Callers must hold the lock.
    fn save_locked(&self, d: &Data) -> Result<(), StoreError> {
        let raw = serde_json::to_vec_pretty(d)?;
        let dir = self.path.parent().unwrap_or_else(|| Path::new("."));
        fs::create_dir_all(dir)?;
        // A unique temp name in the target directory, then fsync + rename.
        let tmp = dir.join(format!(
            ".store-{}.tmp",
            {
                let mut b = [0u8; 8];
                rand::thread_rng().fill_bytes(&mut b);
                hex::encode(b)
            }
        ));
        {
            use std::io::Write;
            let mut f = fs::File::create(&tmp)?;
            f.write_all(&raw)?;
            f.sync_all()?;
        }
        // The document holds secrets; keep it readable only by the owner.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600))?;
        }
        fs::rename(&tmp, &self.path)?;
        Ok(())
    }

    /// Runs `f` against the document and persists when it reports a change.
    fn update<T>(
        &self,
        f: impl FnOnce(&mut Data) -> Result<(bool, T), StoreError>,
    ) -> Result<T, StoreError> {
        let mut guard = self.data.lock().unwrap();
        let (changed, out) = f(&mut guard)?;
        if changed {
            self.save_locked(&guard)?;
        }
        Ok(out)
    }

    /// Read-only access to the document.
    fn read<T>(&self, f: impl FnOnce(&Data) -> T) -> T {
        let guard = self.data.lock().unwrap();
        f(&guard)
    }

    // ---- settings --------------------------------------------------------

    /// Returns a copy of the current settings.
    pub fn settings(&self) -> Settings {
        self.read(|d| d.settings.clone())
    }

    /// Mutates settings via `f` and persists the result.
    pub fn update_settings(&self, f: impl FnOnce(&mut Settings)) -> Result<(), StoreError> {
        self.update(|d| {
            f(&mut d.settings);
            Ok((true, ()))
        })
    }

    fn init_settings(&self) -> Result<(), StoreError> {
        self.update(|d| {
            let mut changed = false;
            if d.settings.session_secret.is_empty() {
                d.settings.session_secret = random_hex(32);
                changed = true;
            }
            if d.settings.sync_interval <= 0 {
                d.settings.sync_interval = 15;
                changed = true;
            }
            if d.settings.max_runs <= 0 {
                d.settings.max_runs = 1000;
                changed = true;
            }
            if d.settings.admin_user.is_empty() {
                d.settings.admin_user = "admin".to_string();
                d.settings.admin_salt = random_hex(16);
                d.settings.admin_pass_hash = hash_password("admin", &d.settings.admin_salt);
                changed = true;
            }
            // Migrate a single legacy OpenList connection (settings.openlist)
            // into the multi-connection model.
            let mut migration_changed = false;
            if !d.settings.openlist.base_url.is_empty() {
                let mut id = String::new();
                for o in &d.openlists {
                    if o.base_url == d.settings.openlist.base_url
                        && o.username == d.settings.openlist.username
                    {
                        id = o.id.clone();
                    }
                }
                if id.is_empty() {
                    id = format!("ol_{}", random_hex(8));
                    d.openlists.push(OpenList {
                        id: id.clone(),
                        name: "默认连接".to_string(),
                        base_url: d.settings.openlist.base_url.clone(),
                        username: d.settings.openlist.username.clone(),
                        password: d.settings.openlist.password.clone(),
                        status: "unknown".to_string(),
                        message: String::new(),
                        last_check: opback_types::zero_time(),
                        created_at: OffsetDateTime::now_utc(),
                    });
                }
                for j in &mut d.jobs {
                    if j.openlist_id.is_empty() {
                        j.openlist_id = id.clone();
                    }
                }
                // Keep settings.openlist populated as a fallback.
                migration_changed = true;
            }
            changed = changed || migration_changed;
            Ok((changed, ()))
        })
    }

    /// Stores a new password hash for the admin account and bumps the session
    /// epoch so any existing sessions are invalidated.
    pub fn set_admin_password(&self, user: &str, password: &str) -> Result<(), StoreError> {
        self.update(|d| {
            let salt = random_hex(16);
            d.settings.admin_user = user.to_string();
            d.settings.admin_salt = salt.clone();
            d.settings.admin_pass_hash = hash_password(password, &salt);
            d.settings.session_epoch += 1;
            Ok((true, ()))
        })
    }

    /// Renames the admin account without touching its credentials.
    pub fn set_admin_user(&self, user: &str) -> Result<(), StoreError> {
        self.update(|d| {
            d.settings.admin_user = user.to_string();
            Ok((true, ()))
        })
    }

    /// Invalidates every outstanding session.
    pub fn bump_session_epoch(&self) -> Result<(), StoreError> {
        self.update(|d| {
            d.settings.session_epoch += 1;
            Ok((true, ()))
        })
    }

    /// Verifies the supplied credentials. Transparently upgrades legacy hashes
    /// to the current PBKDF2 scheme on a successful login.
    pub fn check_admin(&self, user: &str, password: &str) -> bool {
        let set = self.settings();
        // Always run the KDF so a wrong username does not short-circuit.
        let ok_pass = verify_password_hash(password, &set.admin_salt, &set.admin_pass_hash);
        let ok_user = ct_eq(user.as_bytes(), set.admin_user.as_bytes());
        if !ok_user || !ok_pass {
            return false;
        }
        if is_legacy_hash(&set.admin_pass_hash) {
            let salt = random_hex(16);
            let hash = hash_password(password, &salt);
            let _ = self.update_settings(|st| {
                st.admin_salt = salt;
                st.admin_pass_hash = hash;
            });
        }
        true
    }

    /// Returns the stored representation of a recovery code, keyed by the
    /// session secret so a leaked store without the secret is not enough to
    /// forge codes.
    pub fn hash_recovery_code(&self, code: &str) -> String {
        let secret = self.settings().session_secret;
        hmac_hex(&secret, &normalize_recovery_code(code))
    }

    /// Stores an unconfirmed TOTP seed during enrolment.
    pub fn set_two_fa_pending(&self, secret: &str) -> Result<(), StoreError> {
        self.update(|d| {
            d.settings.twofa_pending = secret.to_string();
            Ok((true, ()))
        })
    }

    /// Activates TOTP with the given seed and recovery hashes.
    pub fn enable_two_fa(&self, secret: &str, recovery_hashes: Vec<String>) -> Result<(), StoreError> {
        self.update(|d| {
            d.settings.twofa_enabled = true;
            d.settings.twofa_secret = secret.to_string();
            d.settings.twofa_pending = String::new();
            d.settings.recovery_hashes = recovery_hashes;
            d.settings.session_epoch += 1;
            Ok((true, ()))
        })
    }

    /// Removes the TOTP seed and recovery codes.
    pub fn disable_two_fa(&self) -> Result<(), StoreError> {
        self.update(|d| {
            d.settings.twofa_enabled = false;
            d.settings.twofa_secret = String::new();
            d.settings.twofa_pending = String::new();
            d.settings.recovery_hashes = Vec::new();
            d.settings.session_epoch += 1;
            Ok((true, ()))
        })
    }

    /// Swaps in a new set of recovery codes.
    pub fn replace_recovery_hashes(&self, hashes: Vec<String>) -> Result<(), StoreError> {
        self.update(|d| {
            d.settings.recovery_hashes = hashes;
            Ok((true, ()))
        })
    }

    /// Removes `hash` and reports whether it was present.
    pub fn consume_recovery_hash(&self, hash: &str) -> bool {
        let mut found = false;
        let res = self.update(|d| {
            let mut kept: Vec<String> = Vec::with_capacity(d.settings.recovery_hashes.len());
            for h in d.settings.recovery_hashes.drain(..) {
                if !found && ct_eq(h.as_bytes(), hash.as_bytes()) {
                    found = true;
                    continue;
                }
                kept.push(h);
            }
            d.settings.recovery_hashes = kept;
            Ok((found, ()))
        });
        res.is_ok() && found
    }

    // ---- nodes -----------------------------------------------------------

    /// Returns all nodes, newest first.
    pub fn list_nodes(&self) -> Vec<Node> {
        self.read(|d| {
            let mut out = d.nodes.clone();
            out.sort_by(|a, b| b.created_at.cmp(&a.created_at));
            out
        })
    }

    /// Looks up a node by ID.
    pub fn get_node(&self, id: &str) -> Result<Node, StoreError> {
        self.read(|d| {
            d.nodes
                .iter()
                .find(|n| n.id == id)
                .cloned()
                .ok_or(StoreError::NotFound)
        })
    }

    /// Finds the node owning an agent token. The comparison is constant-time
    /// so token bytes cannot be probed through timing.
    pub fn node_by_token(&self, token: &str) -> Result<Node, StoreError> {
        if token.is_empty() {
            return Err(StoreError::NotFound);
        }
        self.read(|d| {
            let mut found: Option<Node> = None;
            for n in &d.nodes {
                if ct_eq(n.token.as_bytes(), token.as_bytes()) {
                    found = Some(n.clone());
                }
            }
            found.ok_or(StoreError::NotFound)
        })
    }

    /// Registers a new node, allocating an ID and token.
    #[allow(clippy::too_many_arguments)]
    pub fn create_node(
        &self,
        name: &str,
        hostname: &str,
        os_name: &str,
        arch: &str,
        version: &str,
    ) -> Result<Node, StoreError> {
        let mut n = Node {
            id: format!("node_{}", random_hex(8)),
            name: if name.is_empty() { hostname.to_string() } else { name.to_string() },
            token: random_hex(24),
            hostname: hostname.to_string(),
            ip: String::new(),
            os: os_name.to_string(),
            arch: arch.to_string(),
            agent_version: version.to_string(),
            // LastSeen stays zero until the agent actually talks to the panel,
            // so a freshly created node is reported as offline.
            last_seen: opback_types::zero_time(),
            uninstalling: false,
            created_at: OffsetDateTime::now_utc(),
        };
        self.update(|d| {
            if n.name.is_empty() {
                n.name = n.hostname.clone();
            }
            d.nodes.push(n.clone());
            Ok((true, ()))
        })?;
        Ok(n)
    }

    /// Applies `f` to the node with the given ID.
    pub fn update_node(&self, id: &str, f: impl FnOnce(&mut Node)) -> Result<(), StoreError> {
        self.update(|d| {
            for n in &mut d.nodes {
                if n.id == id {
                    f(n);
                    return Ok((true, ()));
                }
            }
            Err(StoreError::NotFound)
        })
    }

    /// Records an agent heartbeat.
    pub fn touch_node(
        &self,
        id: &str,
        hostname: &str,
        os_name: &str,
        arch: &str,
        version: &str,
        ip: &str,
    ) -> Result<(), StoreError> {
        self.update_node(id, |n| {
            n.last_seen = OffsetDateTime::now_utc();
            if !hostname.is_empty() {
                n.hostname = hostname.to_string();
            }
            if !os_name.is_empty() {
                n.os = os_name.to_string();
            }
            if !arch.is_empty() {
                n.arch = arch.to_string();
            }
            if !version.is_empty() {
                n.agent_version = version.to_string();
            }
            if !ip.is_empty() {
                n.ip = ip.to_string();
            }
        })
    }

    /// Records the peer address a node last connected from, without touching
    /// its heartbeat timestamp. Used at registration time.
    pub fn set_node_ip(&self, id: &str, ip: &str) -> Result<(), StoreError> {
        if ip.is_empty() {
            return Ok(());
        }
        self.update_node(id, |n| n.ip = ip.to_string())
    }

    /// Removes a node and every job belonging to it.
    pub fn delete_node(&self, id: &str) -> Result<(), StoreError> {
        self.update(|d| {
            let before = d.nodes.len();
            d.nodes.retain(|n| n.id != id);
            if d.nodes.len() == before {
                return Err(StoreError::NotFound);
            }
            d.jobs.retain(|j| j.node_id != id);
            Ok((true, ()))
        })
    }

    /// Removes every job belonging to a node while keeping the node itself
    /// (used when starting a graceful remote uninstall).
    pub fn delete_jobs_by_node(&self, id: &str) -> Result<(), StoreError> {
        self.update(|d| {
            d.jobs.retain(|j| j.node_id != id);
            Ok((true, ()))
        })
    }

    /// Flips the node's uninstall flag.
    pub fn set_node_uninstalling(&self, id: &str, v: bool) -> Result<(), StoreError> {
        self.update_node(id, |n| n.uninstalling = v)
    }

    // ---- OpenList connections ---------------------------------------------

    /// Returns all configured OpenList connections, oldest first.
    pub fn list_openlists(&self) -> Vec<OpenList> {
        self.read(|d| {
            let mut out = d.openlists.clone();
            out.sort_by(|a, b| a.created_at.cmp(&b.created_at));
            out
        })
    }

    /// Looks up a connection by ID.
    pub fn get_openlist(&self, id: &str) -> Result<OpenList, StoreError> {
        self.read(|d| {
            d.openlists
                .iter()
                .find(|o| o.id == id)
                .cloned()
                .ok_or(StoreError::NotFound)
        })
    }

    /// Persists a new connection.
    pub fn create_openlist(&self, mut o: OpenList) -> Result<OpenList, StoreError> {
        o.id = format!("ol_{}", random_hex(8));
        o.created_at = OffsetDateTime::now_utc();
        if o.status.is_empty() {
            o.status = "unknown".to_string();
        }
        self.update(|d| {
            d.openlists.push(o.clone());
            Ok((true, ()))
        })?;
        Ok(o)
    }

    /// Applies `f` to the connection with the given ID.
    pub fn update_openlist(
        &self,
        id: &str,
        f: impl FnOnce(&mut OpenList),
    ) -> Result<OpenList, StoreError> {
        self.update(|d| {
            for o in &mut d.openlists {
                if o.id == id {
                    f(o);
                    let updated = o.clone();
                    return Ok((true, updated));
                }
            }
            Err(StoreError::NotFound)
        })
    }

    /// Removes a connection. Jobs referencing it are cleared.
    pub fn delete_openlist(&self, id: &str) -> Result<(), StoreError> {
        self.update(|d| {
            let before = d.openlists.len();
            d.openlists.retain(|o| o.id != id);
            if d.openlists.len() == before {
                return Err(StoreError::NotFound);
            }
            for j in &mut d.jobs {
                if j.openlist_id == id {
                    j.openlist_id = String::new();
                }
            }
            Ok((true, ()))
        })
    }

    /// Records the result of a connection test.
    pub fn set_openlist_status(&self, id: &str, status: &str, message: &str) -> Result<(), StoreError> {
        self.update(|d| {
            for o in &mut d.openlists {
                if o.id == id {
                    o.status = status.to_string();
                    o.message = message.to_string();
                    o.last_check = OffsetDateTime::now_utc();
                    return Ok((true, ()));
                }
            }
            Err(StoreError::NotFound)
        })
    }

    /// Returns how many jobs use a connection.
    pub fn count_jobs_by_openlist(&self, id: &str) -> usize {
        self.read(|d| d.jobs.iter().filter(|j| j.openlist_id == id).count())
    }

    /// Resolves a connection's display name, tolerating deletions.
    pub fn openlist_name(&self, id: &str) -> String {
        self.read(|d| {
            d.openlists
                .iter()
                .find(|o| o.id == id)
                .map(|o| o.name.clone())
                .unwrap_or_default()
        })
    }

    /// Creates or updates the connection used by the panel's bootstrap flags
    /// and by jobs without an explicit OpenListID.
    pub fn ensure_default_openlist(
        &self,
        base_url: &str,
        username: &str,
        password: &str,
    ) -> Result<(), StoreError> {
        self.update(|d| {
            for o in &mut d.openlists {
                if o.name == "默认连接" || o.base_url == base_url {
                    if !base_url.is_empty() {
                        o.base_url = base_url.to_string();
                    }
                    if !username.is_empty() {
                        o.username = username.to_string();
                    }
                    if !password.is_empty() {
                        o.password = password.to_string();
                    }
                    return Ok((true, ()));
                }
            }
            d.openlists.push(OpenList {
                id: format!("ol_{}", random_hex(8)),
                name: "默认连接".to_string(),
                base_url: base_url.to_string(),
                username: username.to_string(),
                password: password.to_string(),
                status: "unknown".to_string(),
                message: String::new(),
                last_check: opback_types::zero_time(),
                created_at: OffsetDateTime::now_utc(),
            });
            Ok((true, ()))
        })
    }

    // ---- jobs ------------------------------------------------------------

    /// Returns all jobs. When `node_id` is non-empty, only that node's jobs
    /// are returned.
    pub fn list_jobs(&self, node_id: &str) -> Vec<opback_types::Job> {
        self.read(|d| {
            let mut out: Vec<_> = d
                .jobs
                .iter()
                .filter(|j| node_id.is_empty() || j.node_id == node_id)
                .cloned()
                .collect();
            out.sort_by(|a, b| b.created_at.cmp(&a.created_at));
            out
        })
    }

    /// Looks up a job by ID.
    pub fn get_job(&self, id: &str) -> Result<opback_types::Job, StoreError> {
        self.read(|d| {
            d.jobs
                .iter()
                .find(|j| j.id == id)
                .cloned()
                .ok_or(StoreError::NotFound)
        })
    }

    /// Persists a new job.
    pub fn create_job(&self, mut j: opback_types::Job) -> Result<opback_types::Job, StoreError> {
        j.id = format!("job_{}", random_hex(8));
        j.created_at = OffsetDateTime::now_utc();
        j.updated_at = j.created_at;
        if j.options.concurrency <= 0 {
            j.options.concurrency = 2;
        }
        self.update(|d| {
            d.jobs.push(j.clone());
            Ok((true, ()))
        })?;
        Ok(j)
    }

    /// Applies `f` to the job with the given ID.
    pub fn update_job(
        &self,
        id: &str,
        f: impl FnOnce(&mut opback_types::Job),
    ) -> Result<opback_types::Job, StoreError> {
        self.update(|d| {
            for j in &mut d.jobs {
                if j.id == id {
                    f(j);
                    j.updated_at = OffsetDateTime::now_utc();
                    let updated = j.clone();
                    return Ok((true, updated));
                }
            }
            Err(StoreError::NotFound)
        })
    }

    /// Removes a job by ID.
    pub fn delete_job(&self, id: &str) -> Result<(), StoreError> {
        self.update(|d| {
            let before = d.jobs.len();
            d.jobs.retain(|j| j.id != id);
            if d.jobs.len() == before {
                return Err(StoreError::NotFound);
            }
            Ok((true, ()))
        })
    }

    // ---- runs ------------------------------------------------------------

    /// Inserts a run or updates an existing one, then prunes history.
    pub fn upsert_run(&self, mut r: Run) -> Result<(), StoreError> {
        self.update(|d| {
            for existing in &mut d.runs {
                if existing.id == r.id {
                    // Keep previously stored logs when the update carries none.
                    if r.log.is_empty() {
                        r.log = std::mem::take(&mut existing.log);
                    }
                    *existing = r;
                    return Ok((true, ()));
                }
            }
            d.runs.push(r);
            let max = d.settings.max_runs;
            if max > 0 && d.runs.len() as i64 > max {
                // Runs are appended roughly in start order; drop the oldest.
                d.runs.sort_by(|a, b| a.started_at.cmp(&b.started_at));
                let keep = max as usize;
                d.runs.drain(..d.runs.len() - keep);
            }
            Ok((true, ()))
        })
    }

    /// Returns runs filtered by `job_id` (optional), most recent first.
    pub fn list_runs(&self, job_id: &str, limit: i64) -> Vec<Run> {
        self.read(|d| {
            let mut out: Vec<_> = d
                .runs
                .iter()
                .filter(|r| job_id.is_empty() || r.job_id == job_id)
                .cloned()
                .collect();
            out.sort_by(|a, b| b.started_at.cmp(&a.started_at));
            if limit > 0 && out.len() as i64 > limit {
                out.truncate(limit as usize);
            }
            out
        })
    }

    /// Resolves a job's display name, tolerating deleted jobs.
    pub fn job_name(&self, id: &str) -> String {
        self.read(|d| {
            d.jobs
                .iter()
                .find(|j| j.id == id)
                .map(|j| j.name.clone())
                .unwrap_or_default()
        })
    }

    /// Returns a stored run by ID.
    pub fn get_run(&self, id: &str) -> Option<Run> {
        self.read(|d| d.runs.iter().find(|r| r.id == id).cloned())
    }

    // ---- notifications ---------------------------------------------------

    /// Records a pushed (or attempted) notification, pruning the oldest
    /// entries so the log stays bounded.
    pub fn add_notification(&self, mut n: Notification) -> Result<(), StoreError> {
        if n.id.is_empty() {
            n.id = format!("ntf_{}", random_hex(8));
        }
        if n.created_at == opback_types::zero_time() {
            n.created_at = OffsetDateTime::now_utc();
        }
        self.update(|d| {
            d.notifications.push(n);
            if d.notifications.len() > MAX_NOTIFICATIONS {
                let drop = d.notifications.len() - MAX_NOTIFICATIONS;
                d.notifications.drain(..drop);
            }
            Ok((true, ()))
        })
    }

    /// Returns notifications, most recent first.
    pub fn list_notifications(&self, limit: i64) -> Vec<Notification> {
        self.read(|d| {
            let mut out = d.notifications.clone();
            out.sort_by(|a, b| b.created_at.cmp(&a.created_at));
            if limit > 0 && out.len() as i64 > limit {
                out.truncate(limit as usize);
            }
            out
        })
    }
}

// ---- crypto helpers ------------------------------------------------------

/// Constant-time byte-slice equality.
pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    a.ct_eq(b).into()
}

/// Derives a PBKDF2-HMAC-SHA256 hash. The stored form is
/// `pbkdf2$<iterations>$<hex>` so the parameters travel with the hash and can
/// be raised later without breaking existing logins.
pub fn hash_password(password: &str, salt: &str) -> String {
    let mut out = [0u8; 32];
    pbkdf2::pbkdf2_hmac::<Sha256>(
        password.as_bytes(),
        salt.as_bytes(),
        PBKDF2_ITERATIONS,
        &mut out,
    );
    format!("pbkdf2${}${}", PBKDF2_ITERATIONS, hex::encode(out))
}

/// Legacy scheme: hex(SHA256(salt + NUL + password)).
fn legacy_hash(password: &str, salt: &str) -> String {
    let mut h = Sha256::new();
    h.update(salt.as_bytes());
    h.update(b"\x00");
    h.update(password.as_bytes());
    hex::encode(h.finalize())
}

fn is_legacy_hash(stored: &str) -> bool {
    !stored.is_empty() && !stored.starts_with("pbkdf2$")
}

/// Checks `password` against `stored`, supporting both the current PBKDF2
/// format and the legacy salted-SHA256 format.
pub fn verify_password_hash(password: &str, salt: &str, stored: &str) -> bool {
    if let Some(rest) = stored.strip_prefix("pbkdf2$") {
        let mut parts = rest.splitn(2, '$');
        let iter_str = parts.next().unwrap_or("");
        let key_hex = parts.next().unwrap_or("");
        let Ok(iterations) = iter_str.parse::<u32>() else { return false };
        if iterations == 0 || key_hex.is_empty() {
            return false;
        }
        let mut out = [0u8; 32];
        pbkdf2::pbkdf2_hmac::<Sha256>(password.as_bytes(), salt.as_bytes(), iterations, &mut out);
        return ct_eq(hex::encode(out).as_bytes(), key_hex.as_bytes());
    }
    if stored.is_empty() {
        return false;
    }
    ct_eq(legacy_hash(password, salt).as_bytes(), stored.as_bytes())
}

/// Returns hex(HMAC-SHA256(key, msg)).
pub fn hmac_hex(key: &str, msg: &str) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(key.as_bytes()).expect("HMAC accepts any key length");
    mac.update(msg.as_bytes());
    hex::encode(mac.finalize().into_bytes())
}

/// Folds case and strips separators so users can type a recovery code with
/// or without dashes.
pub fn normalize_recovery_code(code: &str) -> String {
    code.trim()
        .to_uppercase()
        .replace('-', "")
        .replace(' ', "")
}

/// n cryptographically random bytes.
pub fn random_bytes(n: usize) -> Vec<u8> {
    let mut b = vec![0u8; n];
    rand::thread_rng().fill_bytes(&mut b);
    b
}

/// n random bytes, hex-encoded.
pub fn random_hex(n: usize) -> String {
    hex::encode(random_bytes(n))
}

// ---- store tests are in tests/store_test.rs ------------------------------
