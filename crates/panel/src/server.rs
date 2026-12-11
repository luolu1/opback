//! Server wiring: sessions, routing, middleware and shared helpers.

use crate::http::{Ctx, Resp};
use crate::ratelimit::RateLimiter;
use crate::tg_status::ChatCache;
use data_encoding::BASE64URL_NOPAD;
use hmac::{Hmac, Mac};
use opback_store::Store;
use opback_types::{Command, Node};
use sha2::Sha256;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use time::format_description::FormatItem;
use time::macros::format_description;
use time::OffsetDateTime;

pub const SESSION_COOKIE: &str = "opback_session";
const TOKEN_SESSION: &str = "s";
const TOKEN_CHALLENGE: &str = "c";

/// Path captures from a matched route pattern.
pub type Params = HashMap<String, String>;
/// A request handler.
pub type Handler = fn(&Arc<Server>, &Ctx, &Params) -> Resp;

/// One route: an exact method, a segment pattern, and whether it needs a
/// session. `{name}` segments capture into [`Params`].
pub struct Route {
    pub method: &'static str,
    pub pattern: &'static str,
    pub admin: bool,
    pub handler: Handler,
}

const COOKIE_TIME_FMT: &[FormatItem<'_>] = format_description!(
    "[weekday repr:short], [day] [month repr:short] [year] [hour]:[minute]:[second] GMT"
);

/// Wires the HTTP routes to the store.
pub struct Server {
    pub store: Arc<Store>,

    agent_dir: Mutex<String>,
    commands: Mutex<HashMap<String, Vec<Command>>>,
    pub chats: Mutex<ChatCache>,

    cookie_secure: AtomicBool,
    agent_public_url: Mutex<String>,
    agent_port: Mutex<u16>,
    trusted_origins: Mutex<Vec<String>>,
    version: Mutex<String>,

    /// Throttles password and 2FA attempts.
    pub login: RateLimiter,
}

impl Server {
    /// Builds a panel server backed by `store`.
    pub fn new(store: Arc<Store>) -> Arc<Self> {
        Arc::new(Self {
            store,
            agent_dir: Mutex::new("bin".to_string()),
            commands: Mutex::new(HashMap::new()),
            chats: Mutex::new(ChatCache::default()),
            cookie_secure: AtomicBool::new(false),
            agent_public_url: Mutex::new(String::new()),
            agent_port: Mutex::new(0),
            trusted_origins: Mutex::new(Vec::new()),
            version: Mutex::new(String::new()),
            login: RateLimiter::new(8, Duration::from_secs(300), Duration::from_secs(600)),
        })
    }

    pub fn set_agent_dir(&self, dir: &str) {
        if !dir.trim().is_empty() {
            *self.agent_dir.lock().unwrap() = dir.to_string();
        }
    }

    pub fn agent_dir(&self) -> String {
        self.agent_dir.lock().unwrap().clone()
    }

    pub fn set_cookie_secure(&self, v: bool) {
        self.cookie_secure.store(v, Ordering::SeqCst);
    }

    pub fn cookie_secure(&self) -> bool {
        self.cookie_secure.load(Ordering::SeqCst)
    }

    pub fn set_agent_public_url(&self, u: &str) {
        *self.agent_public_url.lock().unwrap() = u.trim().trim_end_matches('/').to_string();
    }

    pub fn set_agent_addr(&self, addr: &str) {
        if let Some((_, port)) = addr.rsplit_once(':') {
            if let Ok(p) = port.parse::<u16>() {
                *self.agent_port.lock().unwrap() = p;
            }
        }
    }

    pub fn set_trusted_origins(&self, origins: &[String]) {
        let mut out = self.trusted_origins.lock().unwrap();
        for o in origins {
            let o = o.trim().trim_end_matches('/');
            if !o.is_empty() {
                out.push(o.to_string());
            }
        }
    }

    pub fn set_version(&self, v: &str) {
        *self.version.lock().unwrap() = v.to_string();
    }

    pub fn version(&self) -> String {
        self.version.lock().unwrap().clone()
    }

    /// The base URL agents should use, honouring the explicit public URL and
    /// otherwise deriving one from the request host plus the agent port.
    pub fn agent_base_url(&self, ctx: &Ctx) -> String {
        let public = self.agent_public_url.lock().unwrap().clone();
        if !public.is_empty() {
            return public;
        }
        let mut host = ctx.header("Host").unwrap_or("").to_string();
        if let Some((h, port)) = host.rsplit_once(':') {
            if port.chars().all(|c| c.is_ascii_digit()) {
                host = h.to_string();
            }
        }
        let scheme = if self.cookie_secure() { "https" } else { "http" };
        let port = *self.agent_port.lock().unwrap();
        if port > 0 {
            host = format!("{}:{}", host, port);
        }
        format!("{}://{}", scheme, host)
    }

    // ---- session tokens --------------------------------------------------

    /// A tamper-evident value bound to the current session epoch.
    pub fn sign_token(&self, kind: &str, subject: &str, exp: OffsetDateTime) -> String {
        let set = self.store.settings();
        let subject_b64 = BASE64URL_NOPAD.encode(subject.as_bytes());
        let payload = format!("{}|{}|{}|{}", kind, subject_b64, set.session_epoch, exp.unix_timestamp());
        let mut mac = Hmac::<Sha256>::new_from_slice(set.session_secret.as_bytes())
            .expect("HMAC accepts any key length");
        mac.update(payload.as_bytes());
        let sig = BASE64URL_NOPAD.encode(&mac.finalize().into_bytes());
        format!("{}.{}", BASE64URL_NOPAD.encode(payload.as_bytes()), sig)
    }

    /// Validates a signed value and returns its subject. Rejects values signed
    /// for a different kind or a stale session epoch.
    pub fn verify_token(&self, value: &str, kind: &str) -> Option<String> {
        let (payload_b64, sig) = value.split_once('.')?;
        let payload_raw = BASE64URL_NOPAD.decode(payload_b64.as_bytes()).ok()?;
        let set = self.store.settings();
        let mut mac = Hmac::<Sha256>::new_from_slice(set.session_secret.as_bytes())
            .expect("HMAC accepts any key length");
        mac.update(&payload_raw);
        let want = BASE64URL_NOPAD.encode(&mac.finalize().into_bytes());
        if !opback_store::ct_eq(want.as_bytes(), sig.as_bytes()) {
            return None;
        }
        let payload = String::from_utf8(payload_raw).ok()?;
        let fields: Vec<&str> = payload.split('|').collect();
        if fields.len() != 4 || fields[0] != kind {
            return None;
        }
        let subj_raw = BASE64URL_NOPAD.decode(fields[1].as_bytes()).ok()?;
        let epoch: i64 = fields[2].parse().ok()?;
        if epoch != set.session_epoch {
            return None;
        }
        let exp: i64 = fields[3].parse().ok()?;
        if OffsetDateTime::now_utc().unix_timestamp() >= exp {
            return None;
        }
        String::from_utf8(subj_raw).ok()
    }

    pub fn sign_session(&self, user: &str, exp: OffsetDateTime) -> String {
        self.sign_token(TOKEN_SESSION, user, exp)
    }

    pub fn verify_session(&self, value: &str) -> bool {
        self.verify_token(value, TOKEN_SESSION).is_some()
    }

    /// A short-lived token that only permits completing the 2FA login step.
    pub fn sign_challenge(&self, exp: OffsetDateTime) -> String {
        self.sign_token(TOKEN_CHALLENGE, "", exp)
    }

    pub fn verify_challenge(&self, value: &str) -> bool {
        self.verify_token(value, TOKEN_CHALLENGE).is_some()
    }

    /// Accepts either a session cookie (web UI) or a bearer token (scripts).
    pub fn check_session(&self, ctx: &Ctx) -> bool {
        if let Some(c) = ctx.cookie(SESSION_COOKIE) {
            if self.verify_session(&c) {
                return true;
            }
        }
        match ctx.header("Authorization") {
            Some(auth) if !auth.is_empty() => self.verify_session(auth),
            _ => false,
        }
    }

    /// Builds the Set-Cookie value for a logged-in session.
    pub fn session_cookie(&self, user: &str) -> String {
        let exp = OffsetDateTime::now_utc() + time::Duration::days(7);
        let value = self.sign_session(user, exp);
        let expires = exp.format(COOKIE_TIME_FMT).unwrap_or_default();
        let mut c = format!(
            "{}={}; Path=/; HttpOnly; SameSite=Lax; Expires={}; Max-Age=604800",
            SESSION_COOKIE, value, expires
        );
        if self.cookie_secure() {
            c.push_str("; Secure");
        }
        c
    }

    pub fn clear_cookie(&self) -> String {
        let mut c = format!(
            "{}=; Path=/; HttpOnly; SameSite=Lax; Expires=Thu, 01 Jan 1970 00:00:00 GMT; Max-Age=0",
            SESSION_COOKIE
        );
        if self.cookie_secure() {
            c.push_str("; Secure");
        }
        c
    }

    // ---- command queue ---------------------------------------------------

    /// Appends a command for a node to pick up on its next sync.
    pub fn enqueue_command(&self, node_id: &str, cmd: Command) {
        let mut cmds = self.commands.lock().unwrap();
        let list = cmds.entry(node_id.to_string()).or_default();
        for c in list.iter() {
            if c.action != cmd.action {
                continue;
            }
            if cmd.action == "cancel" && c.run_id == cmd.run_id {
                return;
            }
            if cmd.action == "run" && c.job_id == cmd.job_id {
                return;
            }
        }
        list.push(cmd);
    }

    /// Returns and clears all pending commands for a node.
    pub fn drain_commands(&self, node_id: &str) -> Vec<Command> {
        let mut cmds = self.commands.lock().unwrap();
        cmds.remove(node_id).unwrap_or_default()
    }

    // ---- dispatch --------------------------------------------------------

    /// Serves one front-end request (UI + admin API).
    pub fn handle_web(self: &Arc<Self>, ctx: Ctx) -> Resp {
        self.dispatch(ctx, web_routes(), true)
    }

    /// Serves one back-end request (agent API + installer).
    pub fn handle_agent(self: &Arc<Self>, ctx: Ctx) -> Resp {
        self.dispatch(ctx, agent_routes(), false)
    }

    fn dispatch(self: &Arc<Self>, ctx: Ctx, routes: Vec<Route>, web: bool) -> Resp {
        if ctx.path != "/healthz" && !ctx.path.starts_with("/api/agent/sync") {
            log_line(&format!("{} {} {}", ctx.method, ctx.path, ""));
        }

        if web && is_mutating(&ctx.method) && ctx.path.starts_with("/api/") {
            if let Some(site) = ctx.header("Sec-Fetch-Site") {
                if site != "same-origin" && site != "none" {
                    let mut r = Resp::err(403, "已拒绝跨站请求");
                    self.sec_headers(&mut r);
                    return r;
                }
            }
            if let Some(origin) = ctx.header("Origin") {
                let host = ctx.header("Host").unwrap_or("");
                if !origin.is_empty() && !self.origin_allowed(origin, host) {
                    let mut r = Resp::err(403, "已拒绝跨站请求");
                    self.sec_headers(&mut r);
                    return r;
                }
            }
        }

        for route in &routes {
            if route.method != ctx.method {
                continue;
            }
            let Some(params) = match_pattern(route.pattern, &ctx.path) else { continue };
            if route.admin && !self.check_session(&ctx) {
                let mut r = Resp::err(401, "authentication required");
                self.sec_headers(&mut r);
                return r;
            }
            let mut resp = (route.handler)(self, &ctx, &params);
            self.sec_headers(&mut resp);
            return resp;
        }

        let mut resp = if web {
            if ctx.path == "/install.sh" || ctx.path.starts_with("/downloads/") {
                Resp::not_found()
            } else {
                crate::ui::serve(&ctx.path)
            }
        } else {
            Resp::not_found()
        };
        self.sec_headers(&mut resp);
        resp
    }

    fn sec_headers(&self, resp: &mut Resp) {
        const CSP: &str = "default-src 'self'; img-src 'self' data:; style-src 'self' 'unsafe-inline'; script-src 'self'; connect-src 'self'; font-src 'self'; base-uri 'none'; form-action 'self'; frame-ancestors 'none'; object-src 'none'";
        resp.headers.push(("X-Content-Type-Options".into(), "nosniff".into()));
        resp.headers.push(("X-Frame-Options".into(), "DENY".into()));
        resp.headers.push(("Referrer-Policy".into(), "no-referrer".into()));
        resp.headers.push(("Cross-Origin-Opener-Policy".into(), "same-origin".into()));
        resp.headers.push(("Content-Security-Policy".into(), CSP.into()));
        if self.cookie_secure() {
            resp.headers.push((
                "Strict-Transport-Security".into(),
                "max-age=31536000; includeSubDomains".into(),
            ));
        }
    }

    /// Reports whether `origin` may call the admin API from a page served by
    /// this panel.
    pub fn origin_allowed(&self, origin: &str, host: &str) -> bool {
        let origin = origin.trim_end_matches('/');
        let Some((_, rest)) = origin.split_once("://") else { return false };
        if rest.is_empty() {
            return false;
        }
        for t in self.trusted_origins.lock().unwrap().iter() {
            if t.eq_ignore_ascii_case(origin) {
                return true;
            }
        }
        rest.eq_ignore_ascii_case(host)
    }
}

/// Replaces the unused import check for Node used by handlers.
pub fn node_online(n: &Node, sync_interval: i64, now: OffsetDateTime) -> bool {
    let mut window = time::Duration::seconds(sync_interval * 4);
    if window < time::Duration::seconds(60) {
        window = time::Duration::seconds(60);
    }
    now - n.last_seen < window
}

fn is_mutating(method: &str) -> bool {
    matches!(method, "POST" | "PUT" | "PATCH" | "DELETE")
}

/// Matches a pattern like `/api/nodes/{id}` against a path, capturing
/// non-literal segments.
fn match_pattern(pattern: &str, path: &str) -> Option<Params> {
    let p_segs: Vec<&str> = pattern.trim_matches('/').split('/').collect();
    let path_norm = if path == "/" { String::new() } else { path.trim_end_matches('/').to_string() };
    let a_segs: Vec<&str> = if path_norm.is_empty() {
        Vec::new()
    } else {
        path_norm.trim_matches('/').split('/').collect()
    };
    if p_segs.len() != a_segs.len() {
        // Allow a pattern of "/" to match the empty path.
        if pattern == "/" && path == "/" {
            return Some(HashMap::new());
        }
        return None;
    }
    let mut params = HashMap::new();
    for (p, a) in p_segs.iter().zip(a_segs.iter()) {
        if let Some(name) = p.strip_prefix('{').and_then(|x| x.strip_suffix('}')) {
            params.insert(name.to_string(), a.to_string());
        } else if p != a {
            return None;
        }
    }
    Some(params)
}

fn log_line(msg: &str) {
    let stamp = OffsetDateTime::now_utc()
        .format(time::macros::format_description!("[year]-[month]-[day] [hour]:[minute]:[second]"))
        .unwrap_or_default();
    println!("{} {}", stamp, msg.trim_end());
}

/// Front-end routes: the embedded UI and the session-authenticated admin API.
pub fn web_routes() -> Vec<Route> {
    use crate::api_admin::*;
    use crate::notify::{
        handle_list_notifications, handle_list_telegram_chats, handle_sync_status,
        handle_test_telegram,
    };
    use crate::api_auth::*;
    use crate::api_openlist::*;
    use crate::api_twofa::*;
    vec![
        Route { method: "GET", pattern: "/healthz", admin: false, handler: handle_health },
        Route { method: "POST", pattern: "/api/auth/login", admin: false, handler: handle_login },
        Route { method: "POST", pattern: "/api/auth/login/2fa", admin: false, handler: handle_login_2fa },
        Route { method: "POST", pattern: "/api/auth/logout", admin: false, handler: handle_logout },
        Route { method: "GET", pattern: "/api/me", admin: true, handler: handle_me },
        Route { method: "GET", pattern: "/api/overview", admin: true, handler: handle_overview },
        Route { method: "GET", pattern: "/api/nodes", admin: true, handler: handle_list_nodes },
        Route { method: "POST", pattern: "/api/nodes", admin: true, handler: handle_create_node },
        Route { method: "GET", pattern: "/api/nodes/{id}", admin: true, handler: handle_get_node },
        Route { method: "DELETE", pattern: "/api/nodes/{id}", admin: true, handler: handle_delete_node },
        Route { method: "GET", pattern: "/api/jobs", admin: true, handler: handle_list_jobs },
        Route { method: "POST", pattern: "/api/jobs", admin: true, handler: handle_create_job },
        Route { method: "GET", pattern: "/api/jobs/{id}", admin: true, handler: handle_get_job },
        Route { method: "PUT", pattern: "/api/jobs/{id}", admin: true, handler: handle_update_job },
        Route { method: "DELETE", pattern: "/api/jobs/{id}", admin: true, handler: handle_delete_job },
        Route { method: "POST", pattern: "/api/jobs/{id}/run", admin: true, handler: handle_run_job },
        Route { method: "GET", pattern: "/api/runs", admin: true, handler: handle_list_runs },
        Route { method: "GET", pattern: "/api/runs/{id}", admin: true, handler: handle_get_run },
        Route { method: "POST", pattern: "/api/runs/{id}/cancel", admin: true, handler: handle_cancel_run },
        Route { method: "GET", pattern: "/api/settings", admin: true, handler: handle_get_settings },
        Route { method: "PUT", pattern: "/api/settings", admin: true, handler: handle_update_settings },
        Route { method: "POST", pattern: "/api/settings/password", admin: true, handler: handle_change_password },
        Route { method: "POST", pattern: "/api/settings/2fa/setup", admin: true, handler: handle_two_fa_setup },
        Route { method: "POST", pattern: "/api/settings/2fa/enable", admin: true, handler: handle_two_fa_enable },
        Route { method: "POST", pattern: "/api/settings/2fa/disable", admin: true, handler: handle_two_fa_disable },
        Route { method: "POST", pattern: "/api/settings/2fa/recovery", admin: true, handler: handle_two_fa_recovery },
        Route { method: "POST", pattern: "/api/settings/telegram/test", admin: true, handler: handle_test_telegram },
        Route { method: "GET", pattern: "/api/settings/telegram/chats", admin: true, handler: handle_list_telegram_chats },
        Route { method: "GET", pattern: "/api/sync-status", admin: true, handler: handle_sync_status },
        Route { method: "GET", pattern: "/api/notifications", admin: true, handler: handle_list_notifications },
        Route { method: "GET", pattern: "/api/openlists", admin: true, handler: handle_list_openlists },
        Route { method: "POST", pattern: "/api/openlists", admin: true, handler: handle_create_openlist },
        Route { method: "GET", pattern: "/api/openlists/{id}", admin: true, handler: handle_get_openlist },
        Route { method: "PUT", pattern: "/api/openlists/{id}", admin: true, handler: handle_update_openlist },
        Route { method: "DELETE", pattern: "/api/openlists/{id}", admin: true, handler: handle_delete_openlist },
        Route { method: "POST", pattern: "/api/openlists/{id}/test", admin: true, handler: handle_test_openlist },
        Route { method: "GET", pattern: "/api/openlist/list", admin: true, handler: handle_browse_openlist },
    ]
}

/// Back-end routes: agent bootstrap and the node-token API.
pub fn agent_routes() -> Vec<Route> {
    use crate::api_agent::*;
    use crate::api_install::*;
    vec![
        Route { method: "GET", pattern: "/healthz", admin: false, handler: handle_health },
        Route { method: "GET", pattern: "/install.sh", admin: false, handler: handle_install_script },
        Route { method: "GET", pattern: "/downloads/agent/{os}/{arch}", admin: false, handler: handle_agent_download },
        Route { method: "POST", pattern: "/api/agent/register", admin: false, handler: handle_agent_register },
        Route { method: "POST", pattern: "/api/agent/sync", admin: false, handler: handle_agent_sync },
        Route { method: "POST", pattern: "/api/agent/uninstall", admin: false, handler: handle_agent_uninstall },
    ]
}

/// Shared health endpoint.
pub fn handle_health(srv: &Arc<Server>, _ctx: &Ctx, _p: &Params) -> Resp {
    #[derive(serde::Serialize)]
    struct H {
        ok: bool,
        version: String,
    }
    Resp::ok(&H { ok: true, version: srv.version() })
}
