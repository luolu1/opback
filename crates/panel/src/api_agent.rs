//! The agent-facing API: register, sync and uninstall.

use crate::http::{Ctx, Resp};
use crate::notify::is_terminal_run;
use crate::server::{Params, Server};
use crate::util::{constant_time_equal, new_token};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

#[derive(Deserialize, Default)]
struct RegisterRequest {
    #[serde(default)]
    name: String,
    #[serde(default)]
    hostname: String,
    #[serde(default)]
    os: String,
    #[serde(default)]
    arch: String,
    #[serde(default)]
    version: String,
    #[serde(default)]
    enroll_token: String,
}

#[derive(Serialize)]
struct RegisterResponse {
    node_id: String,
    token: String,
}

pub fn handle_agent_register(srv: &Arc<Server>, ctx: &Ctx, _p: &Params) -> Resp {
    let req: RegisterRequest = match ctx.decode_json() {
        Ok(r) => r,
        Err(resp) => return resp,
    };

    let settings = srv.store.settings();
    let token_configured = !settings.enroll_token.is_empty();
    if token_configured && !constant_time_equal(&req.enroll_token, &settings.enroll_token) {
        return Resp::err(403, "注册密钥无效");
    }

    let name = if req.name.is_empty() { req.hostname.clone() } else { req.name.clone() };
    let ip = ctx.remote_ip.clone();

    // Re-registering with a known name reuses the existing record (with a
    // fresh token) so a node that lost its local state does not show up
    // twice — but only when the caller proved possession of the enrollment
    // token (or the node's own token).
    let presented = ctx.header("X-Node-Token").unwrap_or("").to_string();
    if token_configured || !presented.is_empty() {
        for n in srv.store.list_nodes() {
            if n.name != name {
                continue;
            }
            if !token_configured && !constant_time_equal(&n.token, &presented) {
                continue;
            }
            let node_id = n.id.clone();
            let (hostname, os_name, arch, version, ip) = (
                req.hostname.clone(),
                req.os.clone(),
                req.arch.clone(),
                req.version.clone(),
                ip.clone(),
            );
            let update = srv.store.update_node(&node_id, |node| {
                node.token = new_token();
                node.hostname = hostname;
                node.os = os_name;
                node.arch = arch;
                node.agent_version = version;
                node.ip = ip;
            });
            if let Err(e) = update {
                return Resp::err(500, &e.to_string());
            }
            let updated = srv.store.get_node(&node_id).unwrap_or(n);
            return Resp::ok(&RegisterResponse { node_id: updated.id, token: updated.token });
        }
    }

    let node = match srv.store.create_node(&name, &req.hostname, &req.os, &req.arch, &req.version) {
        Ok(n) => n,
        Err(e) => return Resp::err(500, &e.to_string()),
    };
    let _ = srv.store.set_node_ip(&node.id, &ip);
    Resp::ok(&RegisterResponse { node_id: node.id, token: node.token })
}

pub fn handle_agent_sync(srv: &Arc<Server>, ctx: &Ctx, _p: &Params) -> Resp {
    let token = ctx.header("X-Node-Token").unwrap_or("");
    let node = match srv.store.node_by_token(token) {
        Ok(n) => n,
        Err(_) => return Resp::err(401, "节点令牌无效"),
    };

    let req: opback_types::SyncRequest = match ctx.decode_json() {
        Ok(r) => r,
        Err(resp) => return resp,
    };

    // Persist any run progress, enriching each record with details the agent
    // does not know (names, source/destination).
    for rep in &req.reports {
        let job = srv.store.get_job(&rep.job_id).ok();
        let name = match &job {
            Some(j) if !j.name.is_empty() => j.name.clone(),
            _ => rep.job_id.clone(),
        };
        let mut run = rep.to_run(&name);
        run.node_id = node.id.clone();
        run.node_name = node.name.clone();
        if let Some(j) = &job {
            run.source = j.source.clone();
            run.dest = j.dest.clone();
            if !j.openlist_id.is_empty() {
                run.openlist_name = srv.store.openlist_name(&j.openlist_id);
            }
        }
        // Remember whether this run already finished so a re-reported terminal
        // state does not push a duplicate notification.
        let prev = srv.store.get_run(&rep.run_id);
        let had_prev = prev.is_some();
        if let Err(e) = srv.store.upsert_run(run.clone()) {
            return Resp::err(500, &e.to_string());
        }
        if is_terminal_run(&run.status)
            && (!had_prev || !is_terminal_run(&prev.unwrap().status))
        {
            srv.notify_run(&run);
        }
    }

    let _ = srv.store.touch_node(
        &node.id,
        &req.hostname,
        &req.os,
        &req.arch,
        &req.agent_version,
        &ctx.remote_ip,
    );

    let settings = srv.store.settings();

    // Hand every configured connection to the agent, keyed by ID, plus the
    // legacy single connection under "" for jobs that do not reference one.
    let mut openlists = std::collections::HashMap::new();
    for o in srv.store.list_openlists() {
        openlists.insert(
            o.id.clone(),
            opback_types::AgentConfig {
                base_url: o.base_url,
                username: o.username,
                password: o.password,
            },
        );
    }
    if !settings.openlist.base_url.is_empty() {
        openlists.entry(String::new()).or_insert(settings.openlist.clone());
    }

    let mut resp = opback_types::SyncResponse {
        node_id: node.id.clone(),
        sync_interval: settings.sync_interval,
        openlists,
        jobs: srv.store.list_jobs(&node.id),
        commands: Vec::new(),
    };
    resp.commands = srv.drain_commands(&node.id);
    Resp::ok(&resp)
}

/// Called by an agent just before it removes itself: deletes the node record.
pub fn handle_agent_uninstall(srv: &Arc<Server>, ctx: &Ctx, _p: &Params) -> Resp {
    let token = ctx.header("X-Node-Token").unwrap_or("");
    let node = match srv.store.node_by_token(token) {
        Ok(n) => n,
        // Already gone: treat as success so the agent can proceed.
        Err(_) => return Resp::ok(&serde_json::json!({"ok": true})),
    };
    if let Err(e) = srv.store.delete_node(&node.id) {
        return Resp::err(500, &e.to_string());
    }
    Resp::ok(&serde_json::json!({"ok": true}))
}
