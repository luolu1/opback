//! Login, 2FA login and session endpoints.

use crate::http::{Ctx, Resp};
use crate::server::{Params, Server, SESSION_COOKIE};
use crate::totp::verify_totp;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::time::Duration;
use time::OffsetDateTime;

#[derive(Deserialize, Default)]
struct LoginRequest {
    #[serde(default)]
    username: String,
    #[serde(default)]
    password: String,
}

#[derive(Serialize)]
struct LoginResponse {
    ok: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    need_2fa: bool,
    #[serde(skip_serializing_if = "String::is_empty")]
    challenge: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    user: String,
    #[serde(skip_serializing_if = "opback_types::is_zero_time", with = "time::serde::rfc3339")]
    expires_at: OffsetDateTime,
}

const SESSION_TTL_DAYS: i64 = 7;

pub fn handle_login(srv: &Arc<Server>, ctx: &Ctx, _p: &Params) -> Resp {
    let req: LoginRequest = match ctx.decode_json() {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    let key = ctx.remote_ip.clone();
    let (ok, wait) = srv.login.allow(&key);
    if !ok {
        return Resp::err(429, &format!("尝试过于频繁，请在 {}后重试", human_wait(wait)));
    }
    if !srv.store.check_admin(&req.username, &req.password) {
        srv.login.fail(&key);
        return Resp::err(401, "用户名或密码错误");
    }
    if srv.store.settings().twofa_enabled {
        // Password accepted, but the session is withheld until the second
        // factor is presented.
        let challenge = srv.sign_challenge(OffsetDateTime::now_utc() + Duration::from_secs(300));
        return Resp::ok(&LoginResponse {
            ok: false,
            need_2fa: true,
            challenge,
            user: String::new(),
            expires_at: OffsetDateTime::now_utc(),
        });
    }
    srv.login.reset(&key);
    finish_login(srv, &req.username)
}

#[derive(Deserialize, Default)]
struct TwoFARequest {
    #[serde(default)]
    challenge: String,
    #[serde(default)]
    code: String,
}

pub fn handle_login_2fa(srv: &Arc<Server>, ctx: &Ctx, _p: &Params) -> Resp {
    let req: TwoFARequest = match ctx.decode_json() {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    let key = ctx.remote_ip.clone();
    let (ok, wait) = srv.login.allow(&key);
    if !ok {
        return Resp::err(429, &format!("尝试过于频繁，请在 {}后重试", human_wait(wait)));
    }
    if !srv.verify_challenge(&req.challenge) {
        return Resp::err(401, "验证已过期，请重新登录");
    }
    let set = srv.store.settings();
    if !set.twofa_enabled {
        srv.login.reset(&key);
        return finish_login(srv, &set.admin_user);
    }
    if verify_totp(&set.twofa_secret, &req.code, OffsetDateTime::now_utc()) {
        srv.login.reset(&key);
        return finish_login(srv, &set.admin_user);
    }
    let h = srv.store.hash_recovery_code(&req.code);
    if srv.store.consume_recovery_hash(&h) {
        srv.login.reset(&key);
        return finish_login(srv, &set.admin_user);
    }
    srv.login.fail(&key);
    Resp::err(401, "验证码错误")
}

/// Issues the session cookie and reports success.
fn finish_login(srv: &Arc<Server>, user: &str) -> Resp {
    let exp = OffsetDateTime::now_utc() + time::Duration::days(SESSION_TTL_DAYS);
    let resp = LoginResponse {
        ok: true,
        need_2fa: false,
        challenge: String::new(),
        user: user.to_string(),
        expires_at: exp,
    };
    Resp::ok(&resp).header("Set-Cookie", &srv.session_cookie(user))
}

/// Reports the signed-in account plus panel metadata the UI needs.
pub fn handle_me(srv: &Arc<Server>, ctx: &Ctx, _p: &Params) -> Resp {
    let set = srv.store.settings();
    #[derive(serde::Serialize)]
    struct Me<'a> {
        user: &'a str,
        twofa: bool,
        agent_url: String,
        version: String,
        cookie_ssl: bool,
    }
    Resp::ok(&Me {
        user: &set.admin_user,
        twofa: set.twofa_enabled,
        agent_url: srv.agent_base_url(ctx),
        version: srv.version(),
        cookie_ssl: srv.cookie_secure(),
    })
}

pub fn handle_logout(srv: &Arc<Server>, _ctx: &Ctx, _p: &Params) -> Resp {
    #[derive(serde::Serialize)]
    struct Ok {
        ok: bool,
    }
    Resp::ok(&Ok { ok: true }).header("Set-Cookie", &srv.clear_cookie())
}

fn human_wait(d: Duration) -> String {
    if d < Duration::from_secs(1) {
        return "稍后".to_string();
    }
    if d < Duration::from_secs(60) {
        return format!("{} 秒", d.as_secs() + 1);
    }
    format!("{} 分钟", d.as_secs() / 60 + 1)
}

#[allow(unused_imports)]
use SESSION_COOKIE as _SESSION_MARKER;
