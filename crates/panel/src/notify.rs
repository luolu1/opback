//! Optional Telegram integration: push notifications for finished runs, plus a
//! tiny long-polling bot that answers /status queries.

use crate::http::{Ctx, Resp};
use crate::server::Server;
use crate::tg_status::{
    build_sync_history_message, build_sync_status, build_tasks_message, format_status_message,
};
use opback_openlist::Cancel;
use opback_types::{Notification, Run, TelegramSettings};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::io::Read;
use std::sync::Arc;
use std::time::Duration;
use time::OffsetDateTime;

/// A chat entry for the "获取 Chat ID" picker.
#[derive(Clone, Debug, Serialize, Default)]
pub struct TgChatInfo {
    pub id: String,
    #[serde(rename = "type")]
    pub type_: String,
    pub name: String,
    pub username: String,
    #[serde(default)]
    pub last_message: String,
}

#[derive(Deserialize, Default, Clone)]
pub struct TgChat {
    #[serde(default)]
    pub id: i64,
    #[serde(default, rename = "type")]
    pub type_: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub first_name: String,
    #[serde(default)]
    pub last_name: String,
}

/// A human-friendly label for a chat, used by the chat picker.
pub fn chat_display_name(c: &TgChat) -> String {
    if !c.title.is_empty() {
        return c.title.clone();
    }
    let n = format!("{} {}", c.first_name, c.last_name).trim().to_string();
    if !n.is_empty() {
        return n;
    }
    if !c.username.is_empty() {
        return format!("@{}", c.username);
    }
    c.id.to_string()
}

#[derive(Deserialize, Default, Clone)]
pub struct TgMessage {
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub chat: TgChat,
}

#[derive(Deserialize, Default, Clone)]
struct TgUpdate {
    #[serde(default)]
    update_id: i64,
    #[serde(default)]
    message: Option<TgMessage>,
}

#[derive(Deserialize, Default)]
struct TgEnvelope {
    #[serde(default)]
    ok: bool,
    #[serde(default)]
    description: String,
    #[serde(default)]
    result: Value,
}

/// One HTTP exchange with the Bot API; returns the envelope's "result".
fn tg_call(token: &str, method: &str, payload: &Value) -> Result<Value, String> {
    if token.trim().is_empty() {
        return Err("未配置 Bot Token".to_string());
    }
    let url = format!("https://api.telegram.org/bot{}/{}", token, method);
    let body = payload.to_string();
    let resp = match tg_agent().post(&url).set("Content-Type", "application/json").send_string(&body) {
        Ok(r) => r,
        Err(ureq::Error::Status(_, r)) => r,
        Err(ureq::Error::Transport(t)) => return Err(t.to_string()),
    };
    let status = resp.status();
    let mut raw = Vec::new();
    resp.into_reader()
        .take(1 << 20)
        .read_to_end(&mut raw)
        .map_err(|e| format!("读取 Telegram 响应失败: {}", e))?;
    let env: TgEnvelope = serde_json::from_slice(&raw)
        .map_err(|e| format!("Telegram 返回异常 (HTTP {}): {}", status, e))?;
    if !env.ok {
        if !env.description.is_empty() {
            return Err(env.description);
        }
        return Err(format!("Telegram 请求失败 (HTTP {})", status));
    }
    Ok(env.result)
}

/// Shared Bot API client with an overall timeout.
fn tg_agent() -> &'static ureq::Agent {
    static AGENT: std::sync::OnceLock<ureq::Agent> = std::sync::OnceLock::new();
    AGENT.get_or_init(|| ureq::AgentBuilder::new().timeout(Duration::from_secs(35)).build())
}

fn tg_send_message(token: &str, chat_id: &str, text: &str) -> Result<(), String> {
    tg_call(
        token,
        "sendMessage",
        &json!({
            "chat_id": chat_id,
            "text": text,
            "parse_mode": "HTML",
            "disable_web_page_preview": true,
        }),
    )
    .map(|_| ())
}

fn tg_get_updates(token: &str, offset: i64, timeout: i64) -> Result<Vec<TgUpdate>, String> {
    let result = tg_call(
        token,
        "getUpdates",
        &json!({
            "offset": offset,
            "timeout": timeout,
            "allowed_updates": ["message"],
        }),
    )?;
    serde_json::from_value(result).map_err(|e| e.to_string())
}

// ---- notifications -------------------------------------------------------

/// Pushes text to Telegram and stores the attempt in the log.
fn send_and_record(srv: &Arc<Server>, tg: &TelegramSettings, text: &str, level: &str, title: &str) -> Result<(), String> {
    let err = tg_send_message(&tg.bot_token, &tg.chat_id, text).err();
    let mut n = Notification {
        id: String::new(),
        level: level.to_string(),
        title: title.to_string(),
        text: text.to_string(),
        channel: "telegram".to_string(),
        ok: err.is_none(),
        error: err.clone().unwrap_or_default(),
        created_at: OffsetDateTime::now_utc(),
    };
    if let Some(e) = &err {
        n.error = e.clone();
    }
    let _ = srv.store.add_notification(n);
    match err {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

impl Server {
    /// Pushes a finished run to Telegram when the operator enabled it. Runs
    /// asynchronously so a slow Telegram call never blocks a sync response.
    pub fn notify_run(self: &Arc<Self>, run: &Run) {
        let tg = self.store.settings().telegram;
        if !tg.enabled || tg.bot_token.is_empty() || tg.chat_id.is_empty() {
            return;
        }
        if !should_notify(&tg, &run.status) {
            return;
        }
        let text = format_run_message(run);
        let level = level_for_status(&run.status).to_string();
        let title = format!("备份{}", status_word(&run.status));
        let srv = Arc::clone(self);
        std::thread::spawn(move || {
            let _ = send_and_record(&srv, &tg, &text, &level, &title);
        });
    }

    /// Remembers a chat the bot has seen.
    pub fn record_chat(&self, c: &TgChat) {
        let info = TgChatInfo {
            id: c.id.to_string(),
            type_: c.type_.clone(),
            name: chat_display_name(c),
            username: c.username.clone(),
            last_message: String::new(),
        };
        self.chats.lock().unwrap().record(c.id, info);
    }

    /// Remembered chats, newest first.
    pub fn recent_chats(&self) -> Vec<TgChatInfo> {
        self.chats.lock().unwrap().recent()
    }
}

/// Reports whether a run has finished (success, partial, failed or cancelled).
pub fn is_terminal_run(status: &str) -> bool {
    matches!(
        status,
        opback_types::RUN_SUCCESS
            | opback_types::RUN_PARTIAL
            | opback_types::RUN_FAILED
            | opback_types::RUN_CANCELLED
    )
}

fn should_notify(tg: &TelegramSettings, status: &str) -> bool {
    match status {
        opback_types::RUN_SUCCESS | opback_types::RUN_PARTIAL => tg.notify_success,
        opback_types::RUN_FAILED | opback_types::RUN_CANCELLED => tg.notify_failure,
        _ => false,
    }
}

fn level_for_status(status: &str) -> &'static str {
    match status {
        opback_types::RUN_SUCCESS => "success",
        opback_types::RUN_FAILED | opback_types::RUN_PARTIAL => "error",
        _ => "info",
    }
}

pub fn status_word(status: &str) -> &'static str {
    match status {
        opback_types::RUN_SUCCESS => "成功",
        opback_types::RUN_PARTIAL => "部分失败",
        opback_types::RUN_FAILED => "失败",
        opback_types::RUN_CANCELLED => "已取消",
        opback_types::RUN_RUNNING => "进行中",
        _ => "未知",
    }
}

pub fn status_icon(status: &str) -> &'static str {
    match status {
        opback_types::RUN_SUCCESS => "✅",
        opback_types::RUN_PARTIAL => "⚠️",
        opback_types::RUN_FAILED => "❌",
        opback_types::RUN_CANCELLED => "⏹️",
        opback_types::RUN_RUNNING => "🔄",
        _ => "⚪",
    }
}

/// HTML-escapes text for Telegram's HTML parse mode.
pub fn tg_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

fn format_run_message(run: &Run) -> String {
    let mut b = String::new();
    let mut title = tg_escape(&run.job_name);
    if !run.node_name.is_empty() {
        title.push_str(&format!(" ({})", tg_escape(&run.node_name)));
    }
    b.push_str(&format!(
        "{} <b>备份{}</b> · {}\n",
        status_icon(&run.status),
        status_word(&run.status),
        title
    ));
    b.push_str(&format!(
        "文件 {} 上传 / {} 跳过 / {} 失败 · {}",
        run.files_done,
        run.files_skipped,
        run.files_failed,
        human_bytes(run.bytes_done)
    ));
    if let Some(d) = run_duration(run) {
        b.push_str(&format!(" · 耗时 {}", d));
    }
    b.push('\n');

    let mut meta = Vec::new();
    if !run.openlist_name.is_empty() {
        meta.push(format!("连接 {}", tg_escape(&run.openlist_name)));
    }
    meta.push(
        run.started_at
            .format(&time::macros::format_description!("[year]-[month]-[day] [hour]:[minute]:[second]"))
            .unwrap_or_default(),
    );
    b.push_str(&meta.join(" · "));

    // Only surface the agent's summary for non-success runs, where it carries
    // the actual error detail.
    if !run.message.is_empty() && run.status != opback_types::RUN_SUCCESS {
        b.push_str(&format!("\n信息：{}", tg_escape(&run.message)));
    }
    b
}

const BOT_COMMANDS: &[(&str, &str)] = &[
    ("status", "各任务最近一次同步状态"),
    ("tasks", "任务列表（连接、路径、计划）"),
    ("sync", "同步历史与成功率"),
    ("id", "获取当前会话的 Chat ID"),
    ("help", "显示帮助"),
];

fn tg_set_commands(token: &str) -> Result<(), String> {
    let cmds: Vec<Value> = BOT_COMMANDS
        .iter()
        .map(|(c, d)| json!({"command": c, "description": d}))
        .collect();
    tg_call(token, "setMyCommands", &json!({"commands": cmds})).map(|_| ())
}

fn help_message(ready: bool) -> String {
    let mut b = String::new();
    b.push_str("🤖 <b>OpenList 备份机器人</b>\n\n");
    b.push_str("/id — 获取当前会话的 Chat ID\n");
    b.push_str("/status — 各任务最近一次同步状态\n");
    b.push_str("/tasks — 任务列表（连接、路径、计划）\n");
    b.push_str("/sync — 同步历史（最近 10 次与成功率）\n");
    b.push_str("/help — 显示本帮助\n");
    if ready {
        b.push_str("\n备份成功或失败时，我会自动推送通知。");
    } else {
        b.push_str("\n⚠️ 尚未配置 Chat ID：先用 /id 获取本会话 ID，填入面板「设置 → Telegram」后，/status、/tasks、/sync 才能使用。");
    }
    b
}

// ---- bot loop ------------------------------------------------------------

impl Server {
    /// Long-polls Telegram for commands until `stop` is set. Polls whenever a
    /// Bot Token is configured—even before Enabled/ChatID are set—so the
    /// operator can use /id during setup.
    pub fn run_bot(self: &Arc<Self>, stop: &Cancel) {
        let mut offset = 0i64;
        let mut last_token = String::new();
        let mut commands_set = String::new();
        let mut backoff = Duration::from_secs(5);
        loop {
            if stop.is_cancelled() {
                return;
            }
            let tg = self.store.settings().telegram;
            if tg.bot_token.trim().is_empty() {
                if !sleep_cancel(stop, Duration::from_secs(10)) {
                    return;
                }
                continue;
            }
            if tg.bot_token != last_token {
                offset = 0;
                last_token = tg.bot_token.clone();
                commands_set.clear();
                backoff = Duration::from_secs(5);
            }
            if commands_set != last_token {
                if tg_set_commands(&tg.bot_token).is_ok() {
                    commands_set = last_token.clone();
                }
            }
            let ups = match tg_get_updates(&tg.bot_token, offset, 25) {
                Ok(u) => u,
                Err(_) => {
                    if !sleep_cancel(stop, backoff) {
                        return;
                    }
                    if backoff < Duration::from_secs(60) {
                        backoff *= 2;
                    }
                    continue;
                }
            };
            backoff = Duration::from_secs(5);
            for u in ups {
                if u.update_id >= offset {
                    offset = u.update_id + 1;
                }
                if let Some(m) = u.message {
                    self.record_chat(&m.chat);
                    // Read the Chat ID fresh: the operator may have just saved
                    // it while we were blocked in the long poll.
                    let fresh = self.store.settings().telegram.chat_id.trim().to_string();
                    self.handle_bot_message(&tg.bot_token, &fresh, &m);
                }
            }
        }
    }

    fn handle_bot_message(self: &Arc<Self>, token: &str, configured: &str, m: &TgMessage) {
        let chat_id = m.chat.id.to_string();
        let (cmd, reply, need_id) = bot_route(&m.text, &chat_id, configured);
        if need_id {
            self.send_bot(token, &chat_id, &need_chat_id_message(&chat_id));
            return;
        }
        if !reply {
            return;
        }
        let text = match cmd.as_str() {
            "/id" => id_message(&chat_id, &m.chat),
            "/start" | "/help" => help_message(!configured.is_empty()),
            "/status" => format_status_message(&build_sync_status(self)),
            "/tasks" => build_tasks_message(self),
            "/sync" => build_sync_history_message(self),
            _ => format!("未知命令。\n\n{}", help_message(true)),
        };
        self.send_bot(token, &chat_id, &text);
    }

    fn send_bot(&self, token: &str, chat_id: &str, text: &str) {
        let _ = tg_send_message(token, chat_id, text);
    }
}

fn sleep_cancel(stop: &Cancel, d: Duration) -> bool {
    let deadline = std::time::Instant::now() + d;
    while std::time::Instant::now() < deadline {
        if stop.is_cancelled() {
            return false;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    !stop.is_cancelled()
}

fn id_message(chat_id: &str, c: &TgChat) -> String {
    let mut reply = format!("🆔 <b>本会话 Chat ID</b>\n<code>{}</code>", chat_id);
    let name = chat_display_name(c);
    if !name.is_empty() {
        reply.push_str(&format!("\n名称：{}", tg_escape(&name)));
    }
    if !c.type_.is_empty() {
        reply.push_str(&format!("\n类型：{}", tg_escape(&c.type_)));
    }
    reply.push_str("\n\n把它填入面板「设置 → Telegram 机器人推送」的 Chat ID 即可。");
    reply
}

fn need_chat_id_message(chat_id: &str) -> String {
    format!(
        "⚠️ <b>请先在面板添加 Chat ID</b>\n<code>{}</code>\n\n打开面板「设置 → Telegram 机器人推送」，把上面的 ID 填入 Chat ID 并保存，即可使用 /status、/tasks、/sync。",
        chat_id
    )
}

/// Decides how to answer a message.
fn bot_route(text: &str, chat_id: &str, configured: &str) -> (String, bool, bool) {
    let cmd = bot_command(text);
    if cmd.is_empty() {
        return (String::new(), false, false);
    }
    match cmd.as_str() {
        "/id" | "/start" | "/help" => return (cmd, true, false),
        _ => {}
    }
    if configured.is_empty() {
        return (cmd, false, true);
    }
    if chat_id != configured {
        return (cmd, false, false);
    }
    (cmd, true, false)
}

/// Normalises a message into a lower-case command, stripping the "@botname"
/// suffix Telegram adds in group chats.
fn bot_command(text: &str) -> String {
    let mut fields = text.trim().split_whitespace();
    let Some(first) = fields.next() else { return String::new() };
    let mut cmd = first.to_lowercase();
    if let Some(i) = cmd.find('@') {
        cmd.truncate(i);
    }
    cmd
}

// ---- HTTP handlers -------------------------------------------------------

pub fn handle_sync_status(srv: &Arc<Server>, _ctx: &Ctx, _p: &crate::server::Params) -> Resp {
    Resp::ok(&build_sync_status(srv))
}

pub fn handle_list_notifications(srv: &Arc<Server>, ctx: &Ctx, _p: &crate::server::Params) -> Resp {
    let mut limit = 100i64;
    if let Some(v) = ctx.query_get("limit") {
        if let Ok(n) = v.parse::<i64>() {
            if n > 0 {
                limit = n;
            }
        }
    }
    Resp::ok(&srv.store.list_notifications(limit))
}

#[derive(Deserialize, Default)]
struct TestTelegramRequest {
    #[serde(default)]
    bot_token: String,
    #[serde(default)]
    chat_id: String,
}

pub fn handle_test_telegram(srv: &Arc<Server>, ctx: &Ctx, _p: &crate::server::Params) -> Resp {
    let req: TestTelegramRequest = match ctx.decode_json() {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    let tg = srv.store.settings().telegram;
    let token = {
        let t = req.bot_token.trim();
        if t.is_empty() { tg.bot_token.clone() } else { t.to_string() }
    };
    let chat_id = {
        let c = req.chat_id.trim();
        if c.is_empty() { tg.chat_id.clone() } else { c.to_string() }
    };
    if token.is_empty() || chat_id.is_empty() {
        return Resp::err(400, "请先填写 Bot Token 与 Chat ID");
    }
    let text = "✅ <b>测试消息</b>\nOpenList 备份面板已成功连接 Telegram 机器人。";
    let tg2 = TelegramSettings { bot_token: token, chat_id, ..Default::default() };
    match send_and_record(srv, &tg2, text, "info", "连接测试") {
        Ok(()) => Resp::ok(&json!({"ok": true})),
        Err(e) => Resp::err(502, &e),
    }
}

pub fn handle_list_telegram_chats(srv: &Arc<Server>, ctx: &Ctx, _p: &crate::server::Params) -> Resp {
    // Prefer chats the running bot already saw.
    let chats = srv.recent_chats();
    if !chats.is_empty() {
        return Resp::ok(&json!({"ok": true, "chats": chats}));
    }
    let token = {
        let t = ctx.query_get("token").unwrap_or("").trim();
        if t.is_empty() { srv.store.settings().telegram.bot_token } else { t.to_string() }
    };
    if token.is_empty() {
        return Resp::err(400, "请先填写 Bot Token");
    }
    match fetch_chats(srv, &token) {
        Ok(chats) => Resp::ok(&json!({"ok": true, "chats": chats})),
        Err(e) => Resp::err(502, &e),
    }
}

/// Asks Telegram for pending updates and extracts distinct chats. `offset=0`
/// leaves updates unconfirmed so the long-polling bot still processes them.
fn fetch_chats(srv: &Arc<Server>, token: &str) -> Result<Vec<TgChatInfo>, String> {
    let result = tg_call(
        token,
        "getUpdates",
        &json!({"offset": 0, "timeout": 0, "allowed_updates": ["message"]}),
    )?;
    let ups: Vec<TgUpdate> = serde_json::from_value(result)
        .map_err(|_| "解析 Telegram 返回失败".to_string())?;
    let mut seen = std::collections::HashSet::new();
    let mut chats = Vec::new();
    for u in ups {
        let Some(m) = u.message else { continue };
        if !seen.insert(m.chat.id) {
            continue;
        }
        srv.record_chat(&m.chat);
        chats.push(TgChatInfo {
            id: m.chat.id.to_string(),
            type_: m.chat.type_.clone(),
            name: chat_display_name(&m.chat),
            username: m.chat.username.clone(),
            last_message: tg_first_line(&m.text),
        });
    }
    Ok(chats)
}

fn tg_first_line(s: &str) -> String {
    let s = s.trim();
    let s = match s.split_once('\n') {
        Some((first, _)) => first,
        None => s,
    };
    let chars: Vec<char> = s.chars().collect();
    if chars.len() > 40 {
        format!("{}…", chars[..40].iter().collect::<String>())
    } else {
        s.to_string()
    }
}

// ---- formatting helpers --------------------------------------------------

pub fn human_bytes(n: i64) -> String {
    let n = n.max(0);
    const UNIT: i64 = 1024;
    if n < UNIT {
        return format!("{} B", n);
    }
    let units = ["KB", "MB", "GB", "TB", "PB"];
    let mut f = n as f64;
    let mut i: isize = -1;
    while f >= UNIT as f64 && i < units.len() as isize - 1 {
        f /= UNIT as f64;
        i += 1;
    }
    let unit = units[i as usize];
    if f >= 10.0 {
        format!("{:.0} {}", f, unit)
    } else {
        format!("{:.1} {}", f, unit)
    }
}

fn run_duration(run: &Run) -> Option<String> {
    if run.started_at == opback_types::zero_time() || run.finished_at == opback_types::zero_time() {
        return None;
    }
    let d = (run.finished_at - run.started_at).whole_seconds();
    if d < 0 {
        return None;
    }
    if d < 60 {
        return Some(format!("{} 秒", d));
    }
    let m = d / 60;
    if m < 60 {
        return Some(format!("{} 分 {} 秒", m, d % 60));
    }
    Some(format!("{} 时 {} 分", m / 60, m % 60))
}

pub fn human_ago(t: OffsetDateTime) -> String {
    if t == opback_types::zero_time() {
        return "从未".to_string();
    }
    let d = (OffsetDateTime::now_utc() - t).whole_seconds();
    if d < 60 {
        return "刚刚".to_string();
    }
    if d < 3600 {
        return format!("{} 分钟前", d / 60);
    }
    if d < 86400 {
        return format!("{} 小时前", d / 3600);
    }
    format!("{} 天前", d / 86400)
}
