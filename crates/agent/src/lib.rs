//! opback backup agent: registers with the panel, pulls its jobs, and uploads
//! files to OpenList on schedule (or once).

pub mod backup;
pub mod cleanup;
pub mod manifest;
pub mod state;
pub mod uninstall;

use crate::backup::{run_backup, Stats};
use crate::manifest::Manifest;
use crate::state::StateStore;
use opback_openlist::{Cancel, Client};
use opback_types::{
    AgentConfig, Job, RunReport, SyncRequest, SyncResponse, RUN_CANCELLED, RUN_FAILED,
    RUN_PARTIAL, RUN_RUNNING, RUN_SUCCESS, TRIGGER_MANUAL, TRIGGER_SCHEDULE,
};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use time::format_description::FormatItem;
use time::macros::format_description;
use time::OffsetDateTime;

/// The agent version reported to the panel (injected at release build time).
pub fn version() -> &'static str {
    env!("OPBACK_BUILD_VERSION")
}

const LOG_STAMP: &[FormatItem<'_>] = format_description!("[year]/[month]/[day] [hour]:[minute]:[second]");

/// Logs a line with a timestamp to stderr, matching the Go `log` format
/// closely enough for operators.
pub fn log_line(msg: &str) {
    let stamp = OffsetDateTime::now_utc()
        .format(LOG_STAMP)
        .unwrap_or_default();
    eprintln!("{} {}", stamp, msg);
}

fn go_os() -> &'static str {
    match std::env::consts::OS {
        "macos" => "darwin",
        other => other,
    }
}

fn go_arch() -> &'static str {
    match std::env::consts::ARCH {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        "x86" => "386",
        other => other,
    }
}

fn hostname() -> String {
    if let Ok(h) = std::fs::read_to_string("/proc/sys/kernel/hostname") {
        let h = h.trim();
        if !h.is_empty() {
            return h.to_string();
        }
    }
    if let Ok(h) = std::env::var("HOSTNAME") {
        if !h.trim().is_empty() {
            return h.trim().to_string();
        }
    }
    "unknown".to_string()
}

/// The agent's static configuration, supplied via flags or a file.
#[derive(Clone, Debug, Default)]
pub struct Config {
    /// The base URL of the management panel.
    pub panel_url: String,
    /// Must match the panel's enroll token when one is configured.
    pub enroll_token: String,
    /// Display name of this node. Defaults to the hostname.
    pub name: String,
    /// Holds the token, last-run times and incremental manifests.
    pub state_dir: String,
    /// The systemd unit the agent runs as, used for self-uninstall.
    pub service_name: String,
    /// Runs every enabled job a single time, then exits.
    pub once: bool,
}

/// Why the agent stopped.
#[derive(Debug)]
pub enum RunError {
    /// A panel-issued uninstall was carried out.
    Uninstalled,
    /// The global cancellation flag was set.
    Cancelled,
    /// Any other fatal error.
    Other(String),
}

impl std::fmt::Display for RunError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RunError::Uninstalled => write!(f, "agent 已卸载"),
            RunError::Cancelled => write!(f, "cancelled"),
            RunError::Other(e) => write!(f, "{}", e),
        }
    }
}

impl std::error::Error for RunError {}

/// The per-machine worker that pulls jobs from the panel and uploads files to
/// OpenList.
pub struct Agent {
    cfg: Config,
    st: StateStore,
    http: ureq::Agent,
    hostname: String,

    // OpenList clients, one per connection configured on the panel, keyed by
    // OpenList ID (the empty key is the legacy single connection).
    ol_cfgs: Mutex<HashMap<String, AgentConfig>>,
    ol_clients: Mutex<HashMap<String, Arc<Client>>>,

    // Jobs last received from the panel.
    jobs: Mutex<Vec<Job>>,

    // Run reports awaiting delivery, keyed by run ID.
    reports: Mutex<HashMap<String, RunReport>>,

    // Jobs currently executing, keyed by job ID.
    running: Mutex<HashSet<String>>,

    // Cancellation handles for runs currently executing, keyed by run ID.
    cancels: Mutex<HashMap<String, Cancel>>,

    // Nudges the main loop to sync immediately.
    nudge: (Mutex<bool>, Condvar),
}

impl Agent {
    /// Constructs an agent, loading any persisted state.
    pub fn new(mut cfg: Config) -> Result<Arc<Self>, String> {
        if cfg.panel_url.is_empty() {
            return Err("必须提供面板地址 (panel-url)".to_string());
        }
        cfg.panel_url = cfg.panel_url.trim_end_matches('/').to_string();
        if cfg.state_dir.is_empty() {
            cfg.state_dir = "./agent-state".to_string();
        }
        let st = StateStore::load(&cfg.state_dir)?;
        let host = hostname();
        if cfg.name.is_empty() {
            cfg.name = host.clone();
        }
        let http = ureq::AgentBuilder::new()
            .timeout(Duration::from_secs(60))
            .build();
        Ok(Arc::new(Self {
            cfg,
            st,
            http,
            hostname: host,
            ol_cfgs: Mutex::new(HashMap::new()),
            ol_clients: Mutex::new(HashMap::new()),
            jobs: Mutex::new(Vec::new()),
            reports: Mutex::new(HashMap::new()),
            running: Mutex::new(HashSet::new()),
            cancels: Mutex::new(HashMap::new()),
            nudge: (Mutex::new(false), Condvar::new()),
        }))
    }

    /// Drives the agent until `global` is cancelled (or, in once mode, until
    /// every enabled job has run a single time).
    pub fn run(self: &Arc<Self>, global: &Cancel) -> Result<(), RunError> {
        log_line(&format!(
            "agent 启动：节点名称={} hostname={} panel={}",
            self.cfg.name, self.hostname, self.cfg.panel_url
        ));

        if self.cfg.once {
            return self.run_once(global);
        }

        let mut interval = Duration::from_secs(15);
        loop {
            if global.is_cancelled() {
                self.cancel_all();
                return Err(RunError::Cancelled);
            }
            match self.sync() {
                Err(e) => {
                    if global.is_cancelled() {
                        self.cancel_all();
                        return Err(RunError::Cancelled);
                    }
                    log_line(&format!("与面板同步失败：{}", e));
                }
                Ok(resp) => {
                    if resp.sync_interval > 0 {
                        interval = Duration::from_secs(resp.sync_interval as u64);
                    }
                    self.set_openlists(resp.openlists);
                    self.set_jobs(resp.jobs.clone());
                    for cmd in &resp.commands {
                        match cmd.action.as_str() {
                            "run" => {
                                if let Some(job) = self.find_job(&cmd.job_id) {
                                    self.start_job(job, TRIGGER_MANUAL);
                                }
                            }
                            "cancel" => {
                                if cmd.run_id.is_empty() {
                                    log_line("忽略无效取消命令：缺少 run_id");
                                    continue;
                                }
                                self.cancel_run(&cmd.run_id);
                            }
                            "uninstall" => {
                                if let Err(e) = self.uninstall() {
                                    log_line(&format!(
                                        "远程卸载失败：{}（请在目标机器上手动清理）",
                                        e
                                    ));
                                }
                                return Err(RunError::Uninstalled);
                            }
                            other => log_line(&format!("忽略未知面板命令：{:?}", other)),
                        }
                    }
                    self.schedule_due(&resp.jobs);
                }
            }

            // Wait for the interval, a sync nudge, or cancellation.
            let deadline = Instant::now() + interval;
            loop {
                if global.is_cancelled() {
                    self.cancel_all();
                    return Err(RunError::Cancelled);
                }
                let now = Instant::now();
                if now >= deadline {
                    break;
                }
                let slice = (deadline - now).min(Duration::from_millis(200));
                if self.wait_nudge(slice) {
                    break;
                }
            }
        }
    }

    /// Executes every enabled job sequentially and pushes the results.
    fn run_once(&self, global: &Cancel) -> Result<(), RunError> {
        let resp = self.sync().map_err(RunError::Other)?;
        self.set_openlists(resp.openlists);
        self.set_jobs(resp.jobs.clone());

        for job in &resp.jobs {
            if !job.enabled {
                continue;
            }
            log_line(&format!("单次模式：执行任务 {}", job.name));
            self.run_job(global.clone(), job.clone(), TRIGGER_MANUAL);
            self.st.set_last_run(&job.id, OffsetDateTime::now_utc());
        }
        if let Err(e) = self.sync() {
            log_line(&format!("上报运行结果失败：{}", e));
        }
        Ok(())
    }

    /// Starts every enabled job whose interval has elapsed.
    fn schedule_due(self: &Arc<Self>, jobs: &[Job]) {
        let now = OffsetDateTime::now_utc();
        for job in jobs {
            if !job.enabled {
                continue;
            }
            let interval = job.effective_interval();
            if interval <= 0 {
                continue;
            }
            let due = match self.st.last_run(&job.id) {
                None => true,
                Some(last) => now - last >= time::Duration::seconds(interval),
            };
            if due {
                self.start_job(job.clone(), TRIGGER_SCHEDULE);
            }
        }
    }

    /// Launches a job unless it is already running.
    fn start_job(self: &Arc<Self>, job: Job, trigger: &'static str) -> bool {
        {
            let mut running = self.running.lock().unwrap();
            if running.contains(&job.id) {
                return false;
            }
            running.insert(job.id.clone());
        }

        let agent = Arc::clone(self);
        let job_id = job.id.clone();
        std::thread::spawn(move || {
            let cancel = Cancel::new();
            agent.run_job(cancel, job, trigger);
            agent.running.lock().unwrap().remove(&job_id);
            agent.st.set_last_run(&job_id, OffsetDateTime::now_utc());
        });
        true
    }

    /// Performs a single backup and records the report.
    fn run_job(&self, cancel: Cancel, job: Job, trigger: &str) {
        let started = OffsetDateTime::now_utc();
        let run_id = format!("run_{}", rand_hex(8));
        self.register_run(&run_id, cancel.clone());
        let _guard = Unregister { map: &self.cancels, id: run_id.clone() };

        let base = RunReport {
            run_id: run_id.clone(),
            job_id: job.id.clone(),
            status: RUN_RUNNING.to_string(),
            trigger: trigger.to_string(),
            started_at: started,
            finished_at: opback_types::zero_time(),
            files_total: 0,
            files_done: 0,
            files_skipped: 0,
            files_failed: 0,
            bytes_total: 0,
            bytes_done: 0,
            message: String::new(),
            log: Vec::new(),
        };
        self.put_report(&run_id, base.clone());
        self.request_sync();
        log_line(&format!("开始任务 {:?}：{} -> {}", job.name, job.source, job.dest));

        let ol = match self.open_list_client_for(&job.openlist_id) {
            Some(c) => c,
            None => {
                let mut failed = base.clone();
                if cancel.is_cancelled() {
                    failed.status = RUN_CANCELLED.to_string();
                    failed.message = "任务已取消".to_string();
                } else {
                    failed.status = RUN_FAILED.to_string();
                    failed.message = "面板尚未配置该任务对应的 OpenList 连接".to_string();
                }
                failed.finished_at = OffsetDateTime::now_utc();
                self.put_report(&run_id, failed.clone());
                self.request_sync();
                log_line(&format!("任务 {:?} 失败：{}", job.name, failed.message));
                return;
            }
        };

        let mf = match Manifest::load(&self.cfg.state_dir, &job.id) {
            Ok(m) => m,
            Err(e) => {
                log_line(&format!(
                    "任务 {:?}：加载增量索引失败（将全量上传）：{}",
                    job.name, e
                ));
                Manifest::empty(&self.cfg.state_dir, &job.id)
            }
        };

        let shared = Arc::new(Mutex::new(RunState::default()));
        let publish = {
            let shared = Arc::clone(&shared);
            let base = base.clone();
            let run_id = run_id.clone();
            move |s: Stats| {
                let r = {
                    let mut g = shared.lock().unwrap();
                    g.latest = s;
                    report_with(&base, &g.latest, &g.lines)
                };
                self.put_report(&run_id, r);
                self.request_sync();
            }
        };
        let logf = {
            let shared = Arc::clone(&shared);
            let base = base.clone();
            let run_id = run_id.clone();
            let job_name = job.name.clone();
            move |msg: &str| {
                let r = {
                    let mut g = shared.lock().unwrap();
                    if g.lines.len() < 200 {
                        g.lines.push(msg.to_string());
                    }
                    report_with(&base, &g.latest, &g.lines)
                };
                self.put_report(&run_id, r);
                self.request_sync();
                log_line(&format!("[{}] {}", job_name, msg));
            }
        };

        logf(&format!("开始任务：{} -> {}", job.source, job.dest));
        let (stats, errs) = run_backup(&ol, &job, &mf, &cancel, &publish, &logf);

        let mut fin = base.clone();
        fin.files_total = stats.files_total;
        fin.files_done = stats.files_done;
        fin.files_skipped = stats.files_skipped;
        fin.files_failed = stats.files_failed;
        fin.bytes_total = stats.bytes_total;
        fin.bytes_done = stats.bytes_done;
        fin.finished_at = OffsetDateTime::now_utc();
        fin.status = final_status(cancel.is_cancelled(), &stats, &errs).to_string();
        fin.message = summary(cancel.is_cancelled(), &stats, &errs);
        fin.log = shared.lock().unwrap().lines.clone();
        self.put_report(&run_id, fin.clone());
        self.request_sync();

        log_line(&format!(
            "任务 {:?} 结束：{}（上传 {}，跳过 {}，失败 {}，共 {} 字节）",
            job.name, fin.status, stats.files_done, stats.files_skipped, stats.files_failed, stats.bytes_done
        ));
    }

    // ---- cancellation ----------------------------------------------------

    fn register_run(&self, run_id: &str, cancel: Cancel) {
        self.cancels.lock().unwrap().insert(run_id.to_string(), cancel);
    }

    fn cancel_run(&self, run_id: &str) {
        if run_id.is_empty() {
            return;
        }
        let cancel = self.cancels.lock().unwrap().get(run_id).cloned();
        if let Some(c) = cancel {
            c.cancel();
        }
    }

    fn cancel_all(&self) {
        let all: Vec<Cancel> = self.cancels.lock().unwrap().values().cloned().collect();
        for c in all {
            c.cancel();
        }
    }

    // ---- reporting -------------------------------------------------------

    fn put_report(&self, run_id: &str, r: RunReport) {
        self.reports.lock().unwrap().insert(run_id.to_string(), r);
    }

    fn snapshot_reports(&self) -> Vec<RunReport> {
        self.reports.lock().unwrap().values().cloned().collect()
    }

    /// Drops reports that reached a terminal state and were delivered.
    fn ack_reports(&self, sent: &[RunReport]) {
        let mut reports = self.reports.lock().unwrap();
        for r in sent {
            if r.status == RUN_RUNNING {
                continue;
            }
            if let Some(cur) = reports.get(&r.run_id) {
                if cur.status == r.status && cur.files_done == r.files_done {
                    reports.remove(&r.run_id);
                }
            }
        }
    }

    fn request_sync(&self) {
        let (lock, cvar) = &self.nudge;
        *lock.lock().unwrap() = true;
        cvar.notify_one();
    }

    /// Waits up to `dur` for a sync nudge; returns true when nudged.
    fn wait_nudge(&self, dur: Duration) -> bool {
        let (lock, cvar) = &self.nudge;
        let guard = lock.lock().unwrap();
        let (mut guard, _timeout) = cvar
            .wait_timeout_while(guard, dur, |nudged| !*nudged)
            .unwrap();
        if *guard {
            *guard = false;
            true
        } else {
            false
        }
    }

    // ---- panel communication --------------------------------------------

    fn register(&self) -> Result<(), String> {
        let body = serde_json::to_vec(&RegisterRequest {
            name: &self.cfg.name,
            hostname: &self.hostname,
            os: go_os(),
            arch: go_arch(),
            version: version(),
            enroll_token: &self.cfg.enroll_token,
        })
        .map_err(|e| format!("序列化注册请求失败: {}", e))?;

        let (status, raw) = http_post(
            &self.http,
            &format!("{}/api/agent/register", self.cfg.panel_url),
            &body,
            &[],
            1 << 20,
        )?;
        if status != 200 {
            return Err(format!(
                "注册失败 (http {}): {}",
                status,
                String::from_utf8_lossy(&raw).trim()
            ));
        }
        let out: RegisterResponse = serde_json::from_slice(&raw)
            .map_err(|e| format!("解析注册响应失败: {}", e))?;
        if out.token.is_empty() {
            return Err("注册响应缺少令牌".to_string());
        }
        log_line(&format!("节点注册成功：{}", out.node_id));
        self.st.set_credentials(&out.node_id, &out.token)
    }

    fn sync(&self) -> Result<SyncResponse, String> {
        let (_, mut token) = self.st.credentials();
        if token.is_empty() {
            self.register()?;
            let (_, t) = self.st.credentials();
            token = t;
        }

        let sent = self.snapshot_reports();
        let body = serde_json::to_vec(&SyncRequest {
            hostname: self.hostname.clone(),
            os: go_os().to_string(),
            arch: go_arch().to_string(),
            agent_version: version().to_string(),
            reports: sent.clone(),
        })
        .map_err(|e| format!("序列化同步请求失败: {}", e))?;

        let (status, raw) = http_post(
            &self.http,
            &format!("{}/api/agent/sync", self.cfg.panel_url),
            &body,
            &[("X-Node-Token", &token)],
            4 << 20,
        )?;

        if status == 401 {
            // Token no longer valid: forget it and register again next cycle.
            let _ = self.st.clear_credentials();
            return Err("节点令牌已失效，将重新注册".to_string());
        }
        if status != 200 {
            return Err(format!(
                "同步失败 (http {}): {}",
                status,
                String::from_utf8_lossy(&raw).trim()
            ));
        }
        let out: SyncResponse =
            serde_json::from_slice(&raw).map_err(|e| format!("解析同步响应失败: {}", e))?;
        self.ack_reports(&sent);
        Ok(out)
    }

    // ---- OpenList clients ------------------------------------------------

    /// Reconciles local clients with the connections the panel sent. Clients
    /// are reused when credentials did not change so a session survives sync.
    fn set_openlists(&self, cfgs: HashMap<String, AgentConfig>) {
        let mut clients = self.ol_clients.lock().unwrap();
        let mut old_cfgs = self.ol_cfgs.lock().unwrap();
        for (id, cfg) in &cfgs {
            if old_cfgs.get(id) == Some(cfg) && clients.contains_key(id) {
                continue;
            }
            old_cfgs.insert(id.clone(), cfg.clone());
            clients.insert(
                id.clone(),
                Arc::new(Client::new(&cfg.base_url, &cfg.username, &cfg.password)),
            );
            if id.is_empty() {
                log_line(&format!("已更新默认 OpenList 连接：{}", cfg.base_url));
            } else {
                log_line(&format!("已更新 OpenList 连接 [{}]：{}", id, cfg.base_url));
            }
        }
        let removed: Vec<String> = clients
            .keys()
            .filter(|id| !cfgs.contains_key(*id))
            .cloned()
            .collect();
        for id in removed {
            clients.remove(&id);
            old_cfgs.remove(&id);
            log_line(&format!("已移除 OpenList 连接 [{}]", id));
        }
    }

    /// Returns the client for a job's OpenList ID. Jobs without an explicit
    /// ID use the legacy single connection ("") or, when only one connection
    /// exists, that one.
    fn open_list_client_for(&self, id: &str) -> Option<Arc<Client>> {
        let clients = self.ol_clients.lock().unwrap();
        if let Some(c) = clients.get(id) {
            return Some(Arc::clone(c));
        }
        if id.is_empty() && clients.len() == 1 {
            return clients.values().next().cloned();
        }
        None
    }

    // ---- job lookup ------------------------------------------------------

    fn set_jobs(&self, jobs: Vec<Job>) {
        *self.jobs.lock().unwrap() = jobs;
    }

    fn find_job(&self, id: &str) -> Option<Job> {
        self.jobs.lock().unwrap().iter().find(|j| j.id == id).cloned()
    }

    // ---- uninstall -------------------------------------------------------

    fn service_name(&self) -> String {
        let s = self.cfg.service_name.trim();
        if s.is_empty() {
            uninstall::DEFAULT_SERVICE_NAME.to_string()
        } else {
            s.to_string()
        }
    }

    /// Notifies the panel, then hands cleanup to a detached child process.
    fn uninstall(&self) -> Result<(), String> {
        log_line("收到卸载指令，开始自卸载流程");
        let (_, token) = self.st.credentials();
        if let Err(e) = self.notify_uninstall(&token) {
            log_line(&format!("通知面板卸载失败（将继续本机清理）：{}", e));
        }
        let binary = std::env::current_exe().ok();
        let script = uninstall::cleanup_script(&self.service_name(), &self.cfg.state_dir, binary.as_deref())
            .ok_or_else(|| format!("当前平台 ({}) 不支持自动卸载", std::env::consts::OS))?;
        uninstall::detach_cleanup(&script).map_err(|e| format!("启动卸载清理进程失败: {}", e))?;
        log_line("已启动后台清理进程，agent 即将退出");
        Ok(())
    }

    fn notify_uninstall(&self, token: &str) -> Result<(), String> {
        if token.is_empty() {
            return Ok(());
        }
        let (status, _) = http_post(
            &self.http,
            &format!("{}/api/agent/uninstall", self.cfg.panel_url),
            b"{}",
            &[("X-Node-Token", token)],
            1 << 20,
        )?;
        if status != 200 {
            return Err(format!("http {}", status));
        }
        Ok(())
    }
}

struct Unregister<'a> {
    map: &'a Mutex<HashMap<String, Cancel>>,
    id: String,
}

impl Drop for Unregister<'_> {
    fn drop(&mut self) {
        self.map.lock().unwrap().remove(&self.id);
    }
}

#[derive(Default)]
struct RunState {
    latest: Stats,
    lines: Vec<String>,
}

fn report_with(base: &RunReport, s: &Stats, log: &[String]) -> RunReport {
    let mut r = base.clone();
    r.files_total = s.files_total;
    r.files_done = s.files_done;
    r.files_skipped = s.files_skipped;
    r.files_failed = s.files_failed;
    r.bytes_total = s.bytes_total;
    r.bytes_done = s.bytes_done;
    r.log = log.to_vec();
    r
}

#[derive(Serialize)]
struct RegisterRequest<'a> {
    name: &'a str,
    hostname: &'a str,
    os: &'a str,
    arch: &'a str,
    version: &'a str,
    enroll_token: &'a str,
}

#[derive(Deserialize)]
struct RegisterResponse {
    #[serde(default)]
    node_id: String,
    #[serde(default)]
    token: String,
}

/// POSTs a JSON body and returns (status, raw body) for both success and
/// HTTP error responses.
fn http_post(
    http: &ureq::Agent,
    url: &str,
    body: &[u8],
    headers: &[(&str, &str)],
    limit: u64,
) -> Result<(u16, Vec<u8>), String> {
    let mut req = http.post(url).set("Content-Type", "application/json");
    for (k, v) in headers {
        req = req.set(k, v);
    }
    let resp = match req.send_bytes(body) {
        Ok(r) => r,
        Err(ureq::Error::Status(_, r)) => r,
        Err(ureq::Error::Transport(t)) => return Err(t.to_string()),
    };
    let status = resp.status();
    let mut raw = Vec::new();
    resp.into_reader()
        .take(limit)
        .read_to_end(&mut raw)
        .map_err(|e| format!("读取响应失败: {}", e))?;
    Ok((status, raw))
}

/// Computes the terminal run status.
pub fn final_status(cancelled: bool, s: &Stats, errs: &[String]) -> &'static str {
    if cancelled {
        return RUN_CANCELLED;
    }
    if s.files_total == 0 && !errs.is_empty() {
        return RUN_FAILED;
    }
    if s.files_failed > 0 && s.files_done == 0 && s.files_skipped == 0 {
        return RUN_FAILED;
    }
    if !errs.is_empty() {
        return RUN_PARTIAL;
    }
    RUN_SUCCESS
}

/// Builds the human-readable run summary.
pub fn summary(cancelled: bool, s: &Stats, errs: &[String]) -> String {
    if cancelled {
        return "任务已取消".to_string();
    }
    if !errs.is_empty() {
        let head = &errs[0];
        if errs.len() > 1 {
            return format!("{} 个错误，示例：{}（另有 {} 条）", errs.len(), head, errs.len() - 1);
        }
        return format!("{} 个错误：{}", errs.len(), head);
    }
    if s.files_total == 0 {
        return "没有需要备份的文件".to_string();
    }
    format!("完成：上传 {}，跳过 {}，共 {} 字节", s.files_done, s.files_skipped, s.bytes_done)
}

/// `n` random bytes, hex-encoded.
pub fn rand_hex(n: usize) -> String {
    use rand::RngCore;
    let mut b = vec![0u8; n];
    rand::thread_rng().fill_bytes(&mut b);
    hex::encode(b)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn final_status_matches_go_rules() {
        let mut s = Stats::default();
        assert_eq!(final_status(true, &s, &[]), RUN_CANCELLED);
        assert_eq!(final_status(false, &s, &[]), RUN_SUCCESS);
        s.files_total = 0;
        assert_eq!(final_status(false, &s, &["boom".into()]), RUN_FAILED);
        let s = Stats { files_total: 3, files_failed: 3, ..Default::default() };
        assert_eq!(final_status(false, &s, &["x".into()]), RUN_FAILED);
        let s = Stats { files_total: 3, files_done: 3, ..Default::default() };
        assert_eq!(final_status(false, &s, &["x".into()]), RUN_PARTIAL);
        assert_eq!(final_status(false, &s, &[]), RUN_SUCCESS);
    }

    #[test]
    fn summary_text() {
        assert_eq!(summary(true, &Stats::default(), &[]), "任务已取消");
        assert_eq!(summary(false, &Stats::default(), &[]), "没有需要备份的文件");
        assert_eq!(
            summary(false, &Stats::default(), &["a".into(), "b".into()]),
            "2 个错误，示例：a（另有 1 条）"
        );
        assert_eq!(
            summary(false, &Stats::default(), &["a".into()]),
            "1 个错误：a"
        );
        let s = Stats { files_total: 1, files_done: 1, bytes_done: 7, ..Default::default() };
        assert_eq!(summary(false, &s, &[]), "完成：上传 1，跳过 0，共 7 字节");
    }

    #[test]
    fn go_platform_names() {
        if cfg!(target_os = "linux") {
            assert_eq!(go_os(), "linux");
        }
        if cfg!(target_arch = "x86_64") {
            assert_eq!(go_arch(), "amd64");
        }
        if cfg!(target_arch = "aarch64") {
            assert_eq!(go_arch(), "arm64");
        }
    }

    #[test]
    fn rand_hex_length() {
        assert_eq!(rand_hex(8).len(), 16);
        assert_eq!(rand_hex(24).len(), 48);
    }
}
