//! Admin API: nodes, jobs, runs, overview and settings.

use crate::http::{Ctx, Resp};
use crate::server::{node_online, Params, Server};
use opback_types::{Command, Job, JobOptions, Node, TelegramSettings};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;
use time::OffsetDateTime;

// ---- nodes ---------------------------------------------------------------

fn node_view_value(srv: &Arc<Server>, n: &Node) -> serde_json::Value {
    let mut n = n.clone();
    n.token = String::new(); // never leak tokens in listings
    let settings = srv.store.settings();
    let status = if node_online(&n, settings.sync_interval, OffsetDateTime::now_utc()) {
        "online"
    } else {
        "offline"
    };
    let job_count = srv.store.list_jobs(&n.id).len();
    let mut v = serde_json::to_value(&n).unwrap_or_default();
    if let Some(map) = v.as_object_mut() {
        map.insert("status".into(), status.into());
        map.insert("job_count".into(), job_count.into());
    }
    v
}

pub fn handle_list_nodes(srv: &Arc<Server>, _ctx: &Ctx, _p: &Params) -> Resp {
    let out: Vec<serde_json::Value> = srv.store.list_nodes().iter().map(|n| node_view_value(srv, n)).collect();
    Resp::ok(&out)
}

pub fn handle_get_node(srv: &Arc<Server>, _ctx: &Ctx, p: &Params) -> Resp {
    let n = match srv.store.get_node(p.get("id").map(|s| s.as_str()).unwrap_or("")) {
        Ok(n) => n,
        Err(_) => return Resp::err(404, "节点不存在"),
    };
    // A single-node fetch includes the token so the operator can configure an
    // agent by hand.
    let mut v = node_view_value(srv, &n);
    if let Some(map) = v.as_object_mut() {
        map.insert("token".into(), n.token.clone().into());
    }
    Resp::ok(&v)
}

#[derive(Deserialize, Default)]
struct CreateNodeRequest {
    #[serde(default)]
    name: String,
}

pub fn handle_create_node(srv: &Arc<Server>, ctx: &Ctx, _p: &Params) -> Resp {
    let req: CreateNodeRequest = match ctx.decode_json() {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    if req.name.trim().is_empty() {
        return Resp::err(400, "节点名称不能为空");
    }
    match srv.store.create_node(&req.name, "", "", "", "") {
        Ok(n) => Resp::ok(&n), // includes the token, shown once
        Err(e) => Resp::err(500, &e.to_string()),
    }
}

pub fn handle_delete_node(srv: &Arc<Server>, ctx: &Ctx, p: &Params) -> Resp {
    let id = p.get("id").map(|s| s.as_str()).unwrap_or("");
    let node = match srv.store.get_node(id) {
        Ok(n) => n,
        Err(_) => return Resp::err(404, "节点不存在"),
    };

    // force=1 removes the record immediately (agent offline or stuck).
    if ctx.query_get("force") == Some("1") {
        if srv.store.delete_node(id).is_err() {
            return Resp::err(404, "节点不存在");
        }
        return Resp::ok(&serde_json::json!({"ok": true, "removed": true}));
    }

    // Graceful path: drop the node's jobs, ask the agent to uninstall itself,
    // and keep the node visible (marked 卸载中) until it confirms.
    if let Err(e) = srv.store.delete_jobs_by_node(id) {
        return Resp::err(500, &e.to_string());
    }
    if let Err(e) = srv.store.set_node_uninstalling(id, true) {
        return Resp::err(500, &e.to_string());
    }
    srv.enqueue_command(id, Command { job_id: String::new(), run_id: String::new(), action: "uninstall".into() });

    let online = node_online(&node, srv.store.settings().sync_interval, OffsetDateTime::now_utc());
    Resp::ok(&serde_json::json!({
        "ok": true,
        "uninstalling": true,
        "online": online,
        "message": "已下发卸载指令，等待 agent 确认",
    }))
}

// ---- jobs ----------------------------------------------------------------

#[derive(Deserialize, Default)]
struct JobRequest {
    #[serde(default)]
    name: String,
    #[serde(default)]
    node_id: String,
    #[serde(default)]
    openlist_id: String,
    #[serde(default)]
    source: String,
    #[serde(default)]
    dest: String,
    #[serde(default)]
    interval: i64,
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default)]
    options: Option<JobOptions>,
}

pub fn handle_list_jobs(srv: &Arc<Server>, ctx: &Ctx, _p: &Params) -> Resp {
    let node_id = ctx.query_get("node_id").unwrap_or("");
    Resp::ok(&srv.store.list_jobs(node_id))
}

pub fn handle_get_job(srv: &Arc<Server>, _ctx: &Ctx, p: &Params) -> Resp {
    match srv.store.get_job(p.get("id").map(|s| s.as_str()).unwrap_or("")) {
        Ok(j) => Resp::ok(&j),
        Err(_) => Resp::err(404, "任务不存在"),
    }
}

pub fn handle_create_job(srv: &Arc<Server>, ctx: &Ctx, _p: &Params) -> Resp {
    let req: JobRequest = match ctx.decode_json() {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    if let Err(e) = validate_job_req(srv, &req) {
        return Resp::err(400, &e);
    }
    let job = Job {
        id: String::new(),
        name: req.name.clone(),
        node_id: req.node_id.clone(),
        openlist_id: req.openlist_id.clone(),
        source: req.source.trim_end_matches('/').to_string(),
        dest: format!("/{}", req.dest.trim_matches('/')),
        interval: req.interval,
        enabled: req.enabled.unwrap_or(true),
        options: normalize_options(req.options.as_ref()),
        created_at: OffsetDateTime::now_utc(),
        updated_at: OffsetDateTime::now_utc(),
    };
    match srv.store.create_job(job) {
        Ok(created) => Resp::ok(&created),
        Err(e) => Resp::err(500, &e.to_string()),
    }
}

pub fn handle_update_job(srv: &Arc<Server>, ctx: &Ctx, p: &Params) -> Resp {
    let req: JobRequest = match ctx.decode_json() {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    if let Err(e) = validate_job_req(srv, &req) {
        return Resp::err(400, &e);
    }
    let enabled = req.enabled;
    let options = normalize_options(req.options.as_ref());
    let result = srv.store.update_job(p.get("id").map(|s| s.as_str()).unwrap_or(""), |j| {
        j.name = req.name.clone();
        j.node_id = req.node_id.clone();
        j.openlist_id = req.openlist_id.clone();
        j.source = req.source.trim_end_matches('/').to_string();
        j.dest = format!("/{}", req.dest.trim_matches('/'));
        j.interval = req.interval;
        if let Some(en) = enabled {
            j.enabled = en;
        }
        j.options = options;
    });
    match result {
        Ok(updated) => Resp::ok(&updated),
        Err(_) => Resp::err(404, "任务不存在"),
    }
}

pub fn handle_delete_job(srv: &Arc<Server>, _ctx: &Ctx, p: &Params) -> Resp {
    match srv.store.delete_job(p.get("id").map(|s| s.as_str()).unwrap_or("")) {
        Ok(()) => Resp::ok(&serde_json::json!({"ok": true})),
        Err(_) => Resp::err(404, "任务不存在"),
    }
}

pub fn handle_run_job(srv: &Arc<Server>, _ctx: &Ctx, p: &Params) -> Resp {
    let j = match srv.store.get_job(p.get("id").map(|s| s.as_str()).unwrap_or("")) {
        Ok(j) => j,
        Err(_) => return Resp::err(404, "任务不存在"),
    };
    srv.enqueue_command(
        &j.node_id,
        Command { job_id: j.id.clone(), run_id: String::new(), action: "run".into() },
    );
    Resp::ok(&serde_json::json!({"ok": true, "queued": true, "node_id": j.node_id}))
}

fn validate_job_req(srv: &Arc<Server>, req: &JobRequest) -> Result<(), String> {
    if req.name.trim().is_empty() {
        return Err("任务名称不能为空".into());
    }
    if req.node_id.trim().is_empty() {
        return Err("必须选择一个节点".into());
    }
    if srv.store.get_node(&req.node_id).is_err() {
        return Err("节点不存在".into());
    }
    if !req.openlist_id.is_empty() && srv.store.get_openlist(&req.openlist_id).is_err() {
        return Err("OpenList 连接不存在".into());
    }
    if req.source.trim().is_empty() {
        return Err("源路径不能为空".into());
    }
    if req.dest.trim().is_empty() {
        return Err("目标路径不能为空".into());
    }
    if !req.dest.starts_with('/') {
        return Err("目标路径必须以 / 开头".into());
    }
    if let Some(opts) = &req.options {
        if opts.staging_dir.len() > 4096 {
            return Err("临时目录路径过长（最多 4096 字节）".into());
        }
    }
    Ok(())
}

fn normalize_options(o: Option<&JobOptions>) -> JobOptions {
    let Some(o) = o else {
        return JobOptions {
            overwrite: true,
            incremental: true,
            concurrency: 2,
            ..Default::default()
        };
    };
    let mut out = o.clone();
    if out.concurrency <= 0 {
        out.concurrency = 2;
    }
    if out.retention_days < 0 {
        out.retention_days = 0;
    }
    if out.retention_days > 3650 {
        out.retention_days = 3650;
    }
    out.staging_dir = out.staging_dir.trim().to_string();
    out
}

// ---- runs ----------------------------------------------------------------

pub fn handle_list_runs(srv: &Arc<Server>, ctx: &Ctx, _p: &Params) -> Resp {
    let job_id = ctx.query_get("job_id").unwrap_or("");
    let mut limit = 100i64;
    if let Some(v) = ctx.query_get("limit") {
        if let Ok(n) = v.parse::<i64>() {
            if n > 0 {
                limit = n;
            }
        }
    }
    Resp::ok(&srv.store.list_runs(job_id, limit))
}

pub fn handle_get_run(srv: &Arc<Server>, _ctx: &Ctx, p: &Params) -> Resp {
    let id = p.get("id").map(|s| s.as_str()).unwrap_or("");
    match srv.store.get_run(id) {
        Some(run) => Resp::ok(&run),
        None => Resp::err(404, "运行记录不存在"),
    }
}

pub fn handle_cancel_run(srv: &Arc<Server>, _ctx: &Ctx, p: &Params) -> Resp {
    let run = match srv.store.get_run(p.get("id").map(|s| s.as_str()).unwrap_or("")) {
        Some(r) => r,
        None => return Resp::err(404, "运行记录不存在"),
    };
    if crate::notify::is_terminal_run(&run.status) {
        return Resp::err(409, "运行已结束，无法取消");
    }
    srv.enqueue_command(
        &run.node_id,
        Command { job_id: run.job_id.clone(), run_id: run.id.clone(), action: "cancel".into() },
    );
    Resp::ok(&serde_json::json!({
        "ok": true,
        "queued": true,
        "run_id": run.id,
        "message": "已下发取消指令，等待 agent 确认",
    }))
}

// ---- overview ------------------------------------------------------------

#[derive(Serialize)]
struct OverviewPoint {
    date: String,
    runs: i64,
    success: i64,
    failed: i64,
    bytes: i64,
}

pub fn handle_overview(srv: &Arc<Server>, _ctx: &Ctx, _p: &Params) -> Resp {
    let settings = srv.store.settings();
    let nodes = srv.store.list_nodes();
    let now = OffsetDateTime::now_utc();

    let online = nodes
        .iter()
        .filter(|n| node_online(n, settings.sync_interval, now))
        .count();
    let jobs = srv.store.list_jobs("");
    let enabled = jobs.iter().filter(|j| j.enabled).count();

    let openlists = srv.store.list_openlists();
    let mut ol_ok = 0;
    let mut ol_err = 0;
    for o in &openlists {
        match o.status.as_str() {
            "ok" => ol_ok += 1,
            "error" => ol_err += 1,
            _ => {}
        }
    }

    let all_runs = srv.store.list_runs("", 0);
    let mut status_counts: HashMap<&str, i64> = HashMap::from([
        (opback_types::RUN_SUCCESS, 0),
        (opback_types::RUN_FAILED, 0),
        (opback_types::RUN_PARTIAL, 0),
        (opback_types::RUN_RUNNING, 0),
    ]);
    let mut bytes_total = 0i64;
    let mut bytes_24h = 0i64;
    let cutoff_24h = now - time::Duration::hours(24);
    for run in &all_runs {
        if let Some(v) = status_counts.get_mut(run.status.as_str()) {
            *v += 1;
        }
        if run.status == opback_types::RUN_SUCCESS || run.status == opback_types::RUN_PARTIAL {
            bytes_total += run.bytes_done;
            if run.started_at > cutoff_24h {
                bytes_24h += run.bytes_done;
            }
        }
    }

    // 14-day daily activity series, oldest first.
    const DAYS: usize = 14;
    let mut series: Vec<OverviewPoint> = Vec::with_capacity(DAYS);
    let mut index: HashMap<String, usize> = HashMap::new();
    for i in 0..DAYS {
        let d = (now - time::Duration::days((DAYS - 1 - i) as i64))
            .date()
            .format(&time::macros::format_description!("[year]-[month]-[day]"))
            .unwrap_or_default();
        index.insert(d.clone(), i);
        series.push(OverviewPoint { date: d, runs: 0, success: 0, failed: 0, bytes: 0 });
    }
    for run in &all_runs {
        if run.started_at == opback_types::zero_time() {
            continue;
        }
        let d = run
            .started_at
            .date()
            .format(&time::macros::format_description!("[year]-[month]-[day]"))
            .unwrap_or_default();
        let Some(i) = index.get(&d).copied() else { continue };
        series[i].runs += 1;
        match run.status.as_str() {
            opback_types::RUN_SUCCESS | opback_types::RUN_PARTIAL => {
                series[i].success += 1;
                series[i].bytes += run.bytes_done;
            }
            opback_types::RUN_FAILED => series[i].failed += 1,
            _ => {}
        }
    }

    Resp::ok(&serde_json::json!({
        "nodes_total": nodes.len(),
        "nodes_online": online,
        "jobs_total": jobs.len(),
        "jobs_enabled": enabled,
        "bytes_total": bytes_total,
        "bytes_24h": bytes_24h,
        "status_counts": status_counts,
        "series": series,
        "openlists": openlists.len(),
        "openlist_ok": ol_ok,
        "openlist_err": ol_err,
        "recent_runs": srv.store.list_runs("", 20),
        "openlist_set": !openlists.is_empty() || !settings.openlist.base_url.is_empty(),
        "sync_interval": settings.sync_interval,
    }))
}

// ---- settings ------------------------------------------------------------

#[derive(Serialize)]
struct SettingsView<'a> {
    admin_user: &'a str,
    enroll_token: &'a str,
    sync_interval: i64,
    max_runs: i64,
    twofa_enabled: bool,
    telegram: TelegramSettings,
}

pub fn handle_get_settings(srv: &Arc<Server>, _ctx: &Ctx, _p: &Params) -> Resp {
    let set = srv.store.settings();
    let mut tg = set.telegram.clone();
    // An unconfigured panel shows both toggles on so enabling the bot does
    // something sensible without extra clicks.
    if tg.bot_token.is_empty() && tg.chat_id.is_empty() && !tg.enabled {
        tg.notify_success = true;
        tg.notify_failure = true;
    }
    Resp::ok(&SettingsView {
        admin_user: &set.admin_user,
        enroll_token: &set.enroll_token,
        sync_interval: set.sync_interval,
        max_runs: set.max_runs,
        twofa_enabled: set.twofa_enabled,
        telegram: tg,
    })
}

#[derive(Deserialize, Default)]
struct UpdateSettingsRequest {
    #[serde(default)]
    enroll_token: Option<String>,
    #[serde(default)]
    sync_interval: Option<i64>,
    #[serde(default)]
    max_runs: Option<i64>,
    #[serde(default)]
    telegram: Option<TelegramSettings>,
}

pub fn handle_update_settings(srv: &Arc<Server>, ctx: &Ctx, _p: &Params) -> Resp {
    let req: UpdateSettingsRequest = match ctx.decode_json() {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    let result = srv.store.update_settings(|set| {
        if let Some(v) = &req.enroll_token {
            set.enroll_token = v.trim().to_string();
        }
        if let Some(v) = req.sync_interval {
            if v > 0 {
                set.sync_interval = v;
            }
        }
        if let Some(v) = req.max_runs {
            if v > 0 {
                set.max_runs = v;
            }
        }
        if let Some(tg) = &req.telegram {
            let mut tg = tg.clone();
            tg.bot_token = tg.bot_token.trim().to_string();
            tg.chat_id = tg.chat_id.trim().to_string();
            set.telegram = tg;
        }
    });
    if let Err(e) = result {
        return Resp::err(500, &e.to_string());
    }
    handle_get_settings(srv, ctx, _p)
}

#[derive(Deserialize, Default)]
struct PasswordRequest {
    #[serde(default)]
    username: String,
    #[serde(default)]
    password: String,
    #[serde(default)]
    current_password: String,
}

pub fn handle_change_password(srv: &Arc<Server>, ctx: &Ctx, _p: &Params) -> Resp {
    let req: PasswordRequest = match ctx.decode_json() {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    let set = srv.store.settings();
    let user = {
        let u = req.username.trim();
        if u.is_empty() { set.admin_user.clone() } else { u.to_string() }
    };
    // Changing the password (or touching a 2FA-protected account) requires
    // re-proving the current password so a hijacked session cannot silently
    // rotate the credentials.
    if !req.password.is_empty() || set.twofa_enabled {
        if !srv.verify_password(&req.current_password) {
            return Resp::err(401, "当前密码错误");
        }
    }
    // An empty password means "only rename the account".
    if req.password.is_empty() {
        if user == set.admin_user {
            return Resp::ok(&serde_json::json!({"ok": true}));
        }
        if let Err(e) = srv.store.set_admin_user(&user) {
            return Resp::err(500, &e.to_string());
        }
        return Resp::ok(&serde_json::json!({"ok": true}));
    }
    if req.password.chars().count() < 8 {
        return Resp::err(400, "密码至少 8 位");
    }
    if let Err(e) = srv.store.set_admin_password(&user, &req.password) {
        return Resp::err(500, &e.to_string());
    }
    // Re-issue the session so the operator who just changed the password is
    // not logged out by the epoch bump.
    let exp = OffsetDateTime::now_utc() + time::Duration::days(7);
    #[derive(Serialize)]
    struct LoginResp {
        ok: bool,
        user: String,
        #[serde(with = "time::serde::rfc3339")]
        expires_at: OffsetDateTime,
    }
    Resp::ok(&LoginResp { ok: true, user: user.clone(), expires_at: exp })
        .header("Set-Cookie", &srv.session_cookie(&user))
}
