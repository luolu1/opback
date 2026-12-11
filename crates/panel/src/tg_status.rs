//! Bot-facing /status, /tasks and /sync rendering, plus display-width helpers.

use crate::notify::{human_ago, status_icon, status_word, tg_escape, TgChatInfo};
use crate::server::Server;
use opback_types::{RUN_FAILED, RUN_PARTIAL, RUN_SUCCESS};
use serde::Serialize;
use std::collections::HashMap;
use std::sync::Arc;
use time::OffsetDateTime;

#[derive(Clone, Debug, Default, Serialize)]
pub struct ChatCache {
    map: HashMap<i64, TgChatInfo>,
    seen: Vec<i64>,
}

impl ChatCache {
    /// Remembers a chat, newest last.
    pub fn record(&mut self, id: i64, info: TgChatInfo) {
        if id == 0 {
            return;
        }
        if !self.map.contains_key(&id) {
            self.seen.push(id);
        }
        self.map.insert(id, info);
    }

    /// Remembered chats, newest first.
    pub fn recent(&self) -> Vec<TgChatInfo> {
        self.seen.iter().rev().filter_map(|id| self.map.get(id).cloned()).collect()
    }
}

/// runeWidth approximates the terminal cell width of a character: East Asian
/// wide and emoji glyphs occupy two cells.
fn rune_width(r: char) -> usize {
    if r == '\u{200D}' || ('\u{FE00}'..='\u{FE0F}').contains(&r) {
        return 0; // ZWJ, variation selectors
    }
    match r as u32 {
        0x1100..=0x115F    // Hangul Jamo
        | 0x2E80..=0x303E  // CJK radicals, Kangxi
        | 0x3041..=0x33FF  // Hiragana .. CJK compatibility
        | 0x3400..=0x4DBF  // CJK extension A
        | 0x4E00..=0x9FFF  // CJK unified ideographs
        | 0xA000..=0xA4CF  // Yi
        | 0xAC00..=0xD7A3  // Hangul syllables
        | 0xF900..=0xFAFF  // CJK compatibility ideographs
        | 0xFE30..=0xFE4F  // CJK compatibility forms
        | 0xFF00..=0xFF60  // Fullwidth forms
        | 0xFFE0..=0xFFE6
        | 0x1F000..=0x1FAFF // emoji, symbols, pictographs
        | 0x2600..=0x27BF  // misc symbols & dingbats
        | 0x2B00..=0x2BFF  // arrows & geometric shapes
        => 2,
        _ => 1,
    }
}

fn display_width(s: &str) -> usize {
    s.chars().map(rune_width).sum()
}

fn pad_right(s: &str, w: usize) -> String {
    let d = display_width(s);
    if d < w {
        format!("{}{}", s, " ".repeat(w - d))
    } else {
        s.to_string()
    }
}

/// Cuts s to at most w cells, appending an ellipsis when shortened.
fn truncate_display(s: &str, w: usize) -> String {
    if w == 0 || display_width(s) <= w {
        return s.to_string();
    }
    let mut out = String::new();
    let mut used = 0;
    for r in s.chars() {
        let rw = rune_width(r);
        if used + rw > w - 1 {
            break;
        }
        out.push(r);
        used += rw;
    }
    out.push('…');
    out
}

/// Lays rows out in aligned columns, HTML-escaped for a <pre> block.
fn render_table(headers: &[&str], rows: &[Vec<String>]) -> String {
    if rows.is_empty() {
        return String::new();
    }
    let cols = headers.len();
    let mut cells: Vec<Vec<String>> = Vec::with_capacity(rows.len());
    let mut widths = vec![0usize; cols];
    for (i, h) in headers.iter().enumerate() {
        widths[i] = display_width(&tg_escape(h));
    }
    for row in rows {
        let mut r = vec![String::new(); cols];
        for c in 0..cols {
            if c < row.len() {
                r[c] = tg_escape(&row[c]);
            }
            let w = display_width(&r[c]);
            if w > widths[c] {
                widths[c] = w;
            }
        }
        cells.push(r);
    }
    let mut out = String::new();
    for (c, h) in headers.iter().enumerate() {
        if c > 0 {
            out.push_str("  ");
        }
        out.push_str(&pad_right(&tg_escape(h), widths[c]));
    }
    out.push('\n');
    for row in &cells {
        for c in 0..cols {
            if c > 0 {
                out.push_str("  ");
            }
            out.push_str(&pad_right(&row[c], widths[c]));
        }
        out.push('\n');
    }
    out.trim_end_matches('\n').to_string()
}

fn wrap_pre(s: &str) -> String {
    if s.is_empty() {
        return String::new();
    }
    format!("<pre>{}</pre>", s)
}

/// Renders "job (node)" for a task.
fn sync_item_label(job_name: &str, node_name: &str) -> String {
    if !node_name.is_empty() {
        format!("{} ({})", job_name, node_name)
    } else {
        job_name.to_string()
    }
}

// ---- /status -------------------------------------------------------------

#[derive(Serialize, Clone)]
pub struct SyncStatusItem {
    pub job_id: String,
    pub job_name: String,
    pub node_id: String,
    pub node_name: String,
    pub node_online: bool,
    pub enabled: bool,
    pub interval: i64,
    pub has_run: bool,
    pub run_id: String,
    pub status: String,
    #[serde(with = "time::serde::rfc3339")]
    pub started_at: OffsetDateTime,
    #[serde(default = "opback_types::zero_time", with = "time::serde::rfc3339")]
    pub finished_at: OffsetDateTime,
    pub files_done: i64,
    pub files_failed: i64,
    pub bytes_done: i64,
    pub message: String,
}

#[derive(Serialize, Clone)]
pub struct SyncStatusResponse {
    #[serde(with = "time::serde::rfc3339")]
    pub generated_at: OffsetDateTime,
    pub nodes_total: usize,
    pub nodes_online: usize,
    pub jobs_total: usize,
    pub success: usize,
    pub failed: usize,
    pub never: usize,
    pub items: Vec<SyncStatusItem>,
}

impl Default for SyncStatusItem {
    fn default() -> Self {
        Self {
            job_id: String::new(),
            job_name: String::new(),
            node_id: String::new(),
            node_name: String::new(),
            node_online: false,
            enabled: false,
            interval: 0,
            has_run: false,
            run_id: String::new(),
            status: String::new(),
            started_at: opback_types::zero_time(),
            finished_at: opback_types::zero_time(),
            files_done: 0,
            files_failed: 0,
            bytes_done: 0,
            message: String::new(),
        }
    }
}

impl Default for SyncStatusResponse {
    fn default() -> Self {
        Self {
            generated_at: opback_types::zero_time(),
            nodes_total: 0,
            nodes_online: 0,
            jobs_total: 0,
            success: 0,
            failed: 0,
            never: 0,
            items: Vec::new(),
        }
    }
}

/// Summarises the latest run of every job, newest first.
pub fn build_sync_status(srv: &Arc<Server>) -> SyncStatusResponse {
    let settings = srv.store.settings();
    let now = OffsetDateTime::now_utc();
    let nodes = srv.store.list_nodes();
    let mut online: HashMap<String, bool> = HashMap::new();
    for n in &nodes {
        online.insert(n.id.clone(), crate::server::node_online(n, settings.sync_interval, now));
    }

    let jobs = srv.store.list_jobs("");
    let mut resp = SyncStatusResponse {
        generated_at: now,
        nodes_total: nodes.len(),
        jobs_total: jobs.len(),
        ..Default::default()
    };
    for n in &nodes {
        if online.get(&n.id).copied().unwrap_or(false) {
            resp.nodes_online += 1;
        }
    }

    for j in &jobs {
        let mut it = SyncStatusItem {
            job_id: j.id.clone(),
            job_name: j.name.clone(),
            node_id: j.node_id.clone(),
            node_online: online.get(&j.node_id).copied().unwrap_or(false),
            enabled: j.enabled,
            interval: j.interval,
            ..Default::default()
        };
        if let Ok(n) = srv.store.get_node(&j.node_id) {
            it.node_name = n.name;
        }
        let runs = srv.store.list_runs(&j.id, 1);
        if let Some(r) = runs.first() {
            it.has_run = true;
            it.run_id = r.id.clone();
            it.status = r.status.clone();
            it.started_at = r.started_at;
            it.finished_at = r.finished_at;
            it.files_done = r.files_done;
            it.files_failed = r.files_failed;
            it.bytes_done = r.bytes_done;
            it.message = r.message.clone();
            match r.status.as_str() {
                RUN_SUCCESS | RUN_PARTIAL => resp.success += 1,
                RUN_FAILED => resp.failed += 1,
                _ => {}
            }
        } else {
            resp.never += 1;
        }
        resp.items.push(it);
    }

    resp.items.sort_by(|a, b| {
        if a.has_run != b.has_run {
            return b.has_run.cmp(&a.has_run);
        }
        b.started_at.cmp(&a.started_at)
    });
    resp
}

pub fn format_status_message(ss: &SyncStatusResponse) -> String {
    let mut b = String::new();
    b.push_str("📊 <b>任务同步状态</b>\n");
    b.push_str(&format!(
        "更新：{}\n",
        ss.generated_at
            .format(&time::macros::format_description!("[year]-[month]-[day] [hour]:[minute]:[second]"))
            .unwrap_or_default()
    ));
    b.push_str(&format!("在线节点：{}/{}\n", ss.nodes_online, ss.nodes_total));
    b.push_str(&format!("成功 {} · 失败 {} · 未运行 {}\n", ss.success, ss.failed, ss.never));
    if ss.items.is_empty() {
        b.push_str("\n暂无任务。");
        return b;
    }
    b.push('\n');
    for it in &ss.items {
        let label = tg_escape(&sync_item_label(&it.job_name, &it.node_name));
        if it.has_run {
            b.push_str(&format!(
                "{} <b>{}</b> — {} · {}\n",
                status_icon(&it.status),
                label,
                status_word(&it.status),
                human_ago(it.started_at),
            ));
        } else if !it.enabled {
            b.push_str(&format!("⚪ <b>{}</b> — 尚未运行（已停用）\n", label));
        } else {
            b.push_str(&format!("⚪ <b>{}</b> — 尚未运行\n", label));
        }
    }
    b.trim_end_matches('\n').to_string()
}

// ---- /tasks --------------------------------------------------------------

pub fn build_tasks_message(srv: &Arc<Server>) -> String {
    let jobs = srv.store.list_jobs("");
    let mut ol_name: HashMap<String, String> = HashMap::new();
    for ol in srv.store.list_openlists() {
        ol_name.insert(ol.id.clone(), ol.name.clone());
    }
    let mut node_name: HashMap<String, String> = HashMap::new();
    for n in srv.store.list_nodes() {
        node_name.insert(n.id.clone(), n.name.clone());
    }

    let mut b = format!("📋 <b>任务列表</b>（共 {} 个）\n", jobs.len());
    if jobs.is_empty() {
        b.push_str("\n暂无任务。");
        return b;
    }

    let rows: Vec<Vec<String>> = jobs
        .iter()
        .map(|j| {
            let ol = ol_name.get(&j.openlist_id).cloned().unwrap_or_default();
            let ol = if ol.is_empty() { "默认连接".to_string() } else { ol };
            vec![
                truncate_display(&sync_item_label(&j.name, node_name.get(&j.node_id).map(|s| s.as_str()).unwrap_or("")), 24),
                truncate_display(&ol, 14),
                truncate_display(&j.source, 22),
                truncate_display(&j.dest, 22),
                human_plan(j.interval, j.enabled),
            ]
        })
        .collect();
    b.push('\n');
    b.push_str(&wrap_pre(&render_table(
        &["任务名称", "OpenList", "源路径", "目标路径", "计划"],
        &rows,
    )));
    b
}

/// Renders a job's schedule.
fn human_plan(interval: i64, enabled: bool) -> String {
    if !enabled {
        return "已停用".to_string();
    }
    if interval <= 0 {
        return "仅手动".to_string();
    }
    human_interval(interval)
}

fn human_interval(sec: i64) -> String {
    if sec < 60 {
        format!("每 {} 秒", sec)
    } else if sec >= 3600 && sec % 3600 == 0 {
        let h = sec / 3600;
        if h % 24 == 0 {
            format!("每 {} 天", h / 24)
        } else {
            format!("每 {} 小时", h)
        }
    } else if sec % 60 == 0 {
        format!("每 {} 分钟", sec / 60)
    } else {
        format!("每 {} 分 {} 秒", sec / 60, sec % 60)
    }
}

// ---- /sync ---------------------------------------------------------------

/// Maps a run status to a coloured square.
fn history_square(status: &str) -> &'static str {
    match status {
        RUN_SUCCESS => "🟩",
        RUN_PARTIAL => "🟨",
        RUN_FAILED => "🟥",
        _ => "⬜",
    }
}

pub fn build_sync_history_message(srv: &Arc<Server>) -> String {
    let jobs = srv.store.list_jobs("");
    let mut node_name: HashMap<String, String> = HashMap::new();
    for n in srv.store.list_nodes() {
        node_name.insert(n.id.clone(), n.name.clone());
    }

    const WINDOW: usize = 10;
    let mut b = format!("📈 <b>同步历史</b>（最近 {} 次）\n", WINDOW);
    b.push_str("🟩 成功 · 🟨 部分失败 · 🟥 失败");
    if jobs.is_empty() {
        b.push_str("\n\n暂无任务。");
        return b;
    }
    for j in &jobs {
        let runs = srv.store.list_runs(&j.id, WINDOW as i64); // newest first
        b.push_str("\n\n");
        b.push_str(&format!(
            "<b>{}</b>\n",
            tg_escape(&sync_item_label(
                &j.name,
                node_name.get(&j.node_id).map(|s| s.as_str()).unwrap_or("")
            ))
        ));
        if runs.is_empty() {
            b.push_str("暂无记录");
            continue;
        }
        let mut squares = String::new();
        let mut succ = 0;
        for r in runs.iter().rev() {
            squares.push_str(history_square(&r.status));
            if r.status == RUN_SUCCESS {
                succ += 1;
            }
        }
        b.push_str(&format!("{} 成功率 {}%", squares, succ * 100 / runs.len()));
    }
    b
}
