//! OpenList connection management and browsing.

use crate::http::{Ctx, Resp};
use crate::server::{Params, Server};
use opback_openlist::{Client, FsObject};
use opback_types::OpenList;
use serde::Deserialize;
use std::sync::Arc;
use std::time::Duration;

/// Masks the password while telling the UI whether one is stored.
fn view_of(o: &OpenList) -> (OpenList, bool) {
    let mut v = o.clone();
    let set = !v.password.is_empty();
    v.password = String::new();
    (v, set)
}

pub fn handle_list_openlists(srv: &Arc<Server>, _ctx: &Ctx, _p: &Params) -> Resp {
    let out: Vec<serde_json::Value> = srv
        .store
        .list_openlists()
        .iter()
        .map(|o| {
            let (v, password_set) = view_of(o);
            let mut val = serde_json::to_value(&v).unwrap_or_default();
            if let Some(map) = val.as_object_mut() {
                map.insert("password_set".into(), password_set.into());
            }
            val
        })
        .collect();
    Resp::ok(&out)
}

pub fn handle_get_openlist(srv: &Arc<Server>, _ctx: &Ctx, p: &Params) -> Resp {
    let o = match srv.store.get_openlist(p.get("id").map(|s| s.as_str()).unwrap_or("")) {
        Ok(o) => o,
        Err(_) => return Resp::err(404, "OpenList 连接不存在"),
    };
    let (v, password_set) = view_of(&o);
    let mut val = serde_json::to_value(&v).unwrap_or_default();
    if let Some(map) = val.as_object_mut() {
        map.insert("password_set".into(), password_set.into());
    }
    Resp::ok(&val)
}

#[derive(Deserialize, Default)]
struct OpenListRequest {
    #[serde(default)]
    name: String,
    #[serde(default)]
    base_url: String,
    #[serde(default)]
    username: String,
    #[serde(default)]
    password: String,
}

fn normalized(req: &OpenListRequest) -> Result<OpenList, String> {
    let url = req.base_url.trim().trim_end_matches('/').to_string();
    if url.is_empty() {
        return Err("OpenList 地址不能为空".into());
    }
    let name = {
        let n = req.name.trim();
        if n.is_empty() { url.clone() } else { n.to_string() }
    };
    Ok(OpenList {
        id: String::new(),
        name,
        base_url: url,
        username: req.username.trim().to_string(),
        password: req.password.clone(),
        status: String::new(),
        message: String::new(),
        last_check: opback_types::zero_time(),
        created_at: opback_types::zero_time(),
    })
}

pub fn handle_create_openlist(srv: &Arc<Server>, ctx: &Ctx, _p: &Params) -> Resp {
    let req: OpenListRequest = match ctx.decode_json() {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    let ol = match normalized(&req) {
        Ok(o) => o,
        Err(e) => return Resp::err(400, &e),
    };
    match srv.store.create_openlist(ol) {
        Ok(created) => {
            let (v, password_set) = view_of(&created);
            let mut val = serde_json::to_value(&v).unwrap_or_default();
            if let Some(map) = val.as_object_mut() {
                map.insert("password_set".into(), password_set.into());
            }
            Resp::ok(&val)
        }
        Err(e) => Resp::err(500, &e.to_string()),
    }
}

pub fn handle_update_openlist(srv: &Arc<Server>, ctx: &Ctx, p: &Params) -> Resp {
    let req: OpenListRequest = match ctx.decode_json() {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    let ol = match normalized(&req) {
        Ok(o) => o,
        Err(e) => return Resp::err(400, &e),
    };
    let result = srv.store.update_openlist(p.get("id").map(|s| s.as_str()).unwrap_or(""), |o| {
        o.name = ol.name.clone();
        o.base_url = ol.base_url.clone();
        o.username = ol.username.clone();
        if !req.password.is_empty() {
            o.password = req.password.clone();
        }
        // Credentials may have changed, so the last test result is stale.
        o.status = "unknown".into();
        o.message = String::new();
    });
    match result {
        Ok(updated) => {
            let (v, password_set) = view_of(&updated);
            let mut val = serde_json::to_value(&v).unwrap_or_default();
            if let Some(map) = val.as_object_mut() {
                map.insert("password_set".into(), password_set.into());
            }
            Resp::ok(&val)
        }
        Err(_) => Resp::err(404, "OpenList 连接不存在"),
    }
}

pub fn handle_delete_openlist(srv: &Arc<Server>, ctx: &Ctx, p: &Params) -> Resp {
    let id = p.get("id").map(|s| s.as_str()).unwrap_or("");
    let n = srv.store.count_jobs_by_openlist(id);
    if n > 0 && ctx.query_get("force") != Some("1") {
        return Resp::err(
            409,
            &format!("仍有 {} 个备份任务在使用该连接，请先改用其它连接，或使用强制删除", n),
        );
    }
    match srv.store.delete_openlist(id) {
        Ok(()) => Resp::ok(&serde_json::json!({"ok": true})),
        Err(_) => Resp::err(404, "OpenList 连接不存在"),
    }
}

/// Resolves a connection into a client. An empty ID falls back to the legacy
/// single connection or, failing that, the only connection.
fn openlist_client_by_id(srv: &Arc<Server>, id: &str) -> Result<Client, String> {
    if !id.is_empty() {
        let o = srv
            .store
            .get_openlist(id)
            .map_err(|_| "OpenList 连接不存在".to_string())?;
        return Ok(Client::new(&o.base_url, &o.username, &o.password));
    }
    let set = srv.store.settings();
    if !set.openlist.base_url.is_empty() {
        return Ok(Client::new(&set.openlist.base_url, &set.openlist.username, &set.openlist.password));
    }
    let list = srv.store.list_openlists();
    if let Some(o) = list.first() {
        return Ok(Client::new(&o.base_url, &o.username, &o.password));
    }
    Err("尚未配置任何 OpenList 连接".into())
}

pub fn handle_test_openlist(srv: &Arc<Server>, _ctx: &Ctx, p: &Params) -> Resp {
    let id = p.get("id").map(|s| s.as_str()).unwrap_or("");
    let o = match srv.store.get_openlist(id) {
        Ok(o) => o,
        Err(_) => return Resp::err(404, "OpenList 连接不存在"),
    };
    let client = Client::new(&o.base_url, &o.username, &o.password);
    // 20s cap so a stuck connection does not pin the worker forever.
    match client.test_connection() {
        Err(e) => {
            let _ = srv.store.set_openlist_status(id, "error", &e.to_string());
            Resp::err(502, &e.to_string())
        }
        Ok(()) => {
            let _ = srv.store.set_openlist_status(id, "ok", "连接正常");
            let updated = srv.store.get_openlist(id).unwrap_or(o);
            let (v, password_set) = view_of(&updated);
            let mut val = serde_json::to_value(&v).unwrap_or_default();
            if let Some(map) = val.as_object_mut() {
                map.insert("password_set".into(), password_set.into());
            }
            Resp::ok(&val)
        }
    }
    .header("_unused", &format!("{}", Duration::from_secs(0).as_secs()))
}

pub fn handle_browse_openlist(srv: &Arc<Server>, ctx: &Ctx, _p: &Params) -> Resp {
    let openlist_id = ctx.query_get("openlist_id").unwrap_or("");
    let client = match openlist_client_by_id(srv, openlist_id) {
        Ok(c) => c,
        Err(e) => return Resp::err(400, &e),
    };
    let dir = {
        let d = ctx.query_get("path").unwrap_or("/");
        if d.is_empty() { "/" } else { d }
    };
    let res = match client.list(dir, false) {
        Ok(r) => r,
        Err(e) => return Resp::err(502, &e.to_string()),
    };
    // The UI only needs directories to pick a destination.
    let dirs: Vec<FsObject> = res.content.into_iter().filter(|e| e.is_dir).collect();
    Resp::ok(&serde_json::json!({"path": dir, "dirs": dirs}))
}
