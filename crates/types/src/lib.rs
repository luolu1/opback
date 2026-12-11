//! Shared data model for the panel and the agent.
//!
//! Every struct is JSON-serialisable so the exact same model travels over the
//! sync API and is persisted by either side. The wire format is byte-compatible
//! with the previous Go implementation (`opback/internal/types`), including the
//! zero time sentinel Go emits for unset `time.Time` fields.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use time::OffsetDateTime;

/// Run status values.
pub const RUN_RUNNING: &str = "running";
pub const RUN_SUCCESS: &str = "success";
/// finished but some files failed
pub const RUN_PARTIAL: &str = "partial";
pub const RUN_FAILED: &str = "failed";
pub const RUN_CANCELLED: &str = "cancelled";

/// Trigger values describe what started a run.
pub const TRIGGER_SCHEDULE: &str = "schedule";
pub const TRIGGER_MANUAL: &str = "manual";

/// Go's `time.Time{}` zero value, which `encoding/json` serialises as
/// `0001-01-01T00:00:00Z` (structs are never omitted by `omitempty`).
pub fn zero_time() -> OffsetDateTime {
    time::macros::datetime!(0001-01-01 00:00:00 UTC)
}

/// True when the value is Go's zero time.
pub fn is_zero_time(t: &OffsetDateTime) -> bool {
    *t == zero_time()
}

fn is_false(b: &bool) -> bool {
    !*b
}

/// An agent registered with the panel.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Node {
    pub id: String,
    pub name: String,
    /// secret, never sent to list endpoints
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub token: String,
    pub hostname: String,
    /// IP is the peer address the panel last observed the agent connecting
    /// from. It is the agent's real network address, which is often more
    /// useful than the self-reported hostname (which may be "localhost" or
    /// stale).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub ip: String,
    pub os: String,
    pub arch: String,
    pub agent_version: String,
    #[serde(with = "time::serde::rfc3339")]
    pub last_seen: OffsetDateTime,
    /// Uninstalling is set once the operator asked the agent to remove itself.
    /// The node stays visible until the agent confirms (or is force-deleted).
    #[serde(default, skip_serializing_if = "is_false")]
    pub uninstalling: bool,
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
}

impl Node {
    pub fn new(id: String, name: String, hostname: String, os: String, arch: String) -> Self {
        let now = OffsetDateTime::now_utc();
        Self {
            id,
            name,
            token: String::new(),
            hostname,
            ip: String::new(),
            os,
            arch,
            agent_version: String::new(),
            last_seen: now,
            uninstalling: false,
            created_at: now,
        }
    }
}

/// Tunes how a backup job is executed.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct JobOptions {
    /// Incremental skips files whose size and modification time match the
    /// last successful upload recorded in the agent's local manifest.
    #[serde(default)]
    pub incremental: bool,
    /// Overwrite allows replacing an existing file at the destination.
    #[serde(default)]
    pub overwrite: bool,
    /// FollowSymlinks follows symbolic links while walking the source.
    #[serde(default)]
    pub follow_symlinks: bool,
    /// Exclude is a list of path globs (relative to the source root) that
    /// are skipped. Matched against the relative path.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exclude: Vec<String>,
    /// Include, when non-empty, restricts the backup to matching relative
    /// paths.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub include: Vec<String>,
    /// Concurrency is the number of files uploaded in parallel.
    #[serde(default)]
    pub concurrency: i64,
    /// DeleteExtra removes files that exist at the destination but are
    /// absent from the source selection (after include/exclude filtering).
    /// When RetentionDays > 0 they are moved to a trash folder instead of
    /// being deleted outright.
    #[serde(default)]
    pub delete_extra: bool,
    /// RetentionDays keeps files moved aside by DeleteExtra in a trash
    /// folder for this many days before they are permanently purged. Only
    /// meaningful when DeleteExtra is set. 0 deletes extras immediately.
    #[serde(default)]
    pub retention_days: i64,
    /// Staging copies every selected file into a temporary directory before
    /// uploading, so a long upload never reads a file that is being written
    /// to. It is opt-in per job and temporarily needs extra disk space.
    #[serde(default, skip_serializing_if = "is_false")]
    pub staging: bool,
    /// StagingDir is where the temporary copy is created. Empty uses the
    /// operating system's temp directory. It must not be inside the source
    /// path.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub staging_dir: String,
    /// VerifyConsistency re-stats every uploaded file. If its size or mtime
    /// changed while it was read, the upload is retried once; if it keeps
    /// changing the run is reported as partial, because the stored copy is
    /// not a consistent snapshot of a file that is being written to. With
    /// Staging enabled the check is applied to the copy step instead.
    #[serde(default, skip_serializing_if = "is_false")]
    pub verify_consistency: bool,
}

/// A single backup definition: copy a local directory on a node to a
/// directory inside OpenList.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Job {
    pub id: String,
    pub name: String,
    pub node_id: String,
    /// which OpenList connection to use; empty means the default one
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub openlist_id: String,
    /// local path on the agent
    pub source: String,
    /// OpenList path, e.g. /backups/web1
    pub dest: String,
    pub interval: i64,
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub options: JobOptions,
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339")]
    pub updated_at: OffsetDateTime,
}

impl Job {
    /// Returns the schedule interval in seconds, applying sane defaults.
    /// A value <= 0 means the job only runs on demand.
    pub fn effective_interval(&self) -> i64 {
        if self.interval < 0 {
            0
        } else {
            self.interval
        }
    }
}

/// One OpenList server the panel can upload to. Credentials are handed to
/// agents during sync, so the same job can target different servers.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OpenList {
    pub id: String,
    pub name: String,
    pub base_url: String,
    pub username: String,
    /// secret, masked in list views
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub password: String,
    /// "unknown" | "ok" | "error"
    pub status: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub message: String,
    #[serde(default = "zero_time", with = "time::serde::rfc3339")]
    pub last_check: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
}

/// One execution of a Job, reported by the agent.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Run {
    pub id: String,
    pub job_id: String,
    pub job_name: String,
    pub node_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub node_name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub openlist_name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub source: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub dest: String,
    pub status: String,
    pub trigger: String,
    #[serde(with = "time::serde::rfc3339")]
    pub started_at: OffsetDateTime,
    #[serde(default = "zero_time", with = "time::serde::rfc3339")]
    pub finished_at: OffsetDateTime,
    #[serde(default)]
    pub files_total: i64,
    #[serde(default)]
    pub files_done: i64,
    #[serde(default)]
    pub files_skipped: i64,
    #[serde(default)]
    pub files_failed: i64,
    #[serde(default)]
    pub bytes_total: i64,
    #[serde(default)]
    pub bytes_done: i64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub message: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub log: Vec<String>,
}

/// The subset of a Run the agent sends to the panel. Status "running"
/// updates live progress; a terminal status finalises the run.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunReport {
    pub run_id: String,
    pub job_id: String,
    pub status: String,
    pub trigger: String,
    #[serde(with = "time::serde::rfc3339")]
    pub started_at: OffsetDateTime,
    #[serde(default = "zero_time", with = "time::serde::rfc3339")]
    pub finished_at: OffsetDateTime,
    #[serde(default)]
    pub files_total: i64,
    #[serde(default)]
    pub files_done: i64,
    #[serde(default)]
    pub files_skipped: i64,
    #[serde(default)]
    pub files_failed: i64,
    #[serde(default)]
    pub bytes_total: i64,
    #[serde(default)]
    pub bytes_done: i64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub message: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub log: Vec<String>,
}

impl RunReport {
    /// Converts a report into a stored Run.
    pub fn to_run(&self, job_name: &str) -> Run {
        Run {
            id: self.run_id.clone(),
            job_id: self.job_id.clone(),
            job_name: job_name.to_string(),
            node_id: String::new(),
            node_name: String::new(),
            openlist_name: String::new(),
            source: String::new(),
            dest: String::new(),
            status: self.status.clone(),
            trigger: self.trigger.clone(),
            started_at: self.started_at,
            finished_at: self.finished_at,
            files_total: self.files_total,
            files_done: self.files_done,
            files_skipped: self.files_skipped,
            files_failed: self.files_failed,
            bytes_total: self.bytes_total,
            bytes_done: self.bytes_done,
            message: self.message.clone(),
            log: self.log.clone(),
        }
    }
}

/// The OpenList connection details handed to agents on sync.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentConfig {
    pub base_url: String,
    pub username: String,
    pub password: String,
}

/// Configures the panel's optional Telegram bot. The bot both pushes run
/// results and answers status queries from the configured chat.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TelegramSettings {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub bot_token: String,
    #[serde(default)]
    pub chat_id: String,
    #[serde(default)]
    pub notify_success: bool,
    #[serde(default)]
    pub notify_failure: bool,
}

/// One message the panel pushed (or attempted to push) to an external
/// channel, retained so the web UI can show what was sent.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Notification {
    pub id: String,
    /// "success" | "error" | "info"
    pub level: String,
    pub title: String,
    pub text: String,
    /// "telegram"
    pub channel: String,
    #[serde(default)]
    pub ok: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub error: String,
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
}

/// The body an agent posts on each heartbeat.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncRequest {
    pub hostname: String,
    pub os: String,
    pub arch: String,
    pub agent_version: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reports: Vec<RunReport>,
}

/// Tells an agent to do something out of band: run a job now, or uninstall
/// itself.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Command {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub job_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub run_id: String,
    pub action: String,
}

/// Everything an agent needs for its next cycle.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncResponse {
    pub node_id: String,
    pub sync_interval: i64,
    /// keyed by OpenList ID
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub openlists: HashMap<String, AgentConfig>,
    #[serde(default)]
    pub jobs: Vec<Job>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub commands: Vec<Command>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn run_json_matches_go_wire_format() {
        let run = Run {
            id: "r1".into(),
            job_id: "j1".into(),
            job_name: "web".into(),
            node_id: "n1".into(),
            node_name: "node-a".into(),
            openlist_name: String::new(),
            source: "/srv".into(),
            dest: "/backups".into(),
            status: RUN_RUNNING.into(),
            trigger: TRIGGER_MANUAL.into(),
            started_at: time::macros::datetime!(2026-01-02 03:04:05 UTC),
            finished_at: zero_time(),
            files_total: 1,
            files_done: 0,
            files_skipped: 0,
            files_failed: 0,
            bytes_total: 10,
            bytes_done: 0,
            message: String::new(),
            log: vec![],
        };
        let js = serde_json::to_string(&run).unwrap();
        // Time fields are always present (Go never omits time.Time).
        assert!(js.contains("\"finished_at\":\"0001-01-01T00:00:00Z\""));
        assert!(js.contains("\"started_at\":\"2026-01-02T03:04:05Z\""));
        // omitempty strings are dropped.
        assert!(!js.contains("openlist_name"));
        assert!(!js.contains("message"));
        assert!(!js.contains("log"));
        // Non-omitempty booleans stay visible.
        let node = Node::new("n1".into(), "a".into(), "h".into(), "linux".into(), "amd64".into());
        let js = serde_json::to_string(&node).unwrap();
        assert!(js.contains("\"uninstalling\":false") == false); // omitted when false
        assert!(js.contains("\"os\":\"linux\""));
    }

    #[test]
    fn run_parses_go_json_with_missing_optional_fields() {
        // Exactly what the Go agent sends for a live-progress report.
        let raw = r#"{
            "run_id":"r1","job_id":"j1","status":"running","trigger":"manual",
            "started_at":"2026-01-02T03:04:05Z","files_total":3,"files_done":1,
            "bytes_total":30,"bytes_done":10,"log":["a"]
        }"#;
        let rep: RunReport = serde_json::from_str(raw).unwrap();
        assert_eq!(rep.files_skipped, 0);
        assert_eq!(rep.finished_at, zero_time());
        assert_eq!(rep.log, vec!["a".to_string()]);
        assert_eq!(rep.message, "");
    }

    #[test]
    fn sync_response_roundtrip() {
        let mut resp = SyncResponse {
            node_id: "n1".into(),
            sync_interval: 15,
            openlists: HashMap::new(),
            jobs: vec![],
            commands: vec![],
        };
        resp.openlists.insert(
            "ol1".into(),
            AgentConfig { base_url: "http://x".into(), username: "u".into(), password: "p".into() },
        );
        let js = serde_json::to_string(&resp).unwrap();
        let back: SyncResponse = serde_json::from_str(&js).unwrap();
        assert_eq!(back.openlists["ol1"].base_url, "http://x");
        assert!(back.jobs.is_empty());
    }

    #[test]
    fn job_effective_interval() {
        let mut job = Job {
            id: "j".into(), name: "n".into(), node_id: "nd".into(),
            openlist_id: String::new(), source: "/s".into(), dest: "/d".into(),
            interval: -5, enabled: true, options: JobOptions::default(),
            created_at: zero_time(), updated_at: zero_time(),
        };
        assert_eq!(job.effective_interval(), 0);
        job.interval = 60;
        assert_eq!(job.effective_interval(), 60);
        job.interval = 0;
        assert_eq!(job.effective_interval(), 0);
    }

    #[test]
    fn job_options_defaults_deserialize() {
        let opts: JobOptions = serde_json::from_str("{}").unwrap();
        assert!(!opts.incremental);
        assert_eq!(opts.concurrency, 0);
        assert!(opts.exclude.is_empty());
        let js = serde_json::to_string(&opts).unwrap();
        assert!(js.contains("\"concurrency\":0"));
        assert!(!js.contains("exclude"));
    }
}
