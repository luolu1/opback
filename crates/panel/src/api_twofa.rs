//! Two-factor enrolment: setup, enable, disable, recovery codes.

use crate::http::{Ctx, Resp};
use crate::server::{Params, Server};
use crate::totp::{new_recovery_codes, new_totp_secret, otpauth_url, verify_totp, RECOVERY_CODE_COUNT, TOTP_ISSUER};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use time::OffsetDateTime;

impl Server {
    /// Re-checks the admin password for sensitive operations.
    pub fn verify_password(&self, password: &str) -> bool {
        let set = self.store.settings();
        self.store.check_admin(&set.admin_user, password)
    }
}

#[derive(Deserialize, Default)]
struct PasswordOnlyRequest {
    #[serde(default)]
    password: String,
}

#[derive(Serialize)]
struct SetupResponse {
    secret: String,
    otpauth: String,
}

pub fn handle_two_fa_setup(srv: &Arc<Server>, ctx: &Ctx, _p: &Params) -> Resp {
    let req: PasswordOnlyRequest = match ctx.decode_json() {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    if !srv.verify_password(&req.password) {
        return Resp::err(401, "当前密码错误");
    }
    let secret = new_totp_secret();
    if secret.is_empty() {
        return Resp::err(500, "无法生成密钥");
    }
    if let Err(e) = srv.store.set_two_fa_pending(&secret) {
        return Resp::err(500, &e.to_string());
    }
    let otpauth = otpauth_url(TOTP_ISSUER, &srv.store.settings().admin_user, &secret);
    Resp::ok(&SetupResponse { secret, otpauth })
}

#[derive(Deserialize, Default)]
struct EnableRequest {
    #[serde(default)]
    password: String,
    #[serde(default)]
    code: String,
}

#[derive(Serialize)]
struct EnableResponse {
    recovery_codes: Vec<String>,
}

pub fn handle_two_fa_enable(srv: &Arc<Server>, ctx: &Ctx, _p: &Params) -> Resp {
    let req: EnableRequest = match ctx.decode_json() {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    let set = srv.store.settings();
    if !srv.verify_password(&req.password) {
        return Resp::err(401, "当前密码错误");
    }
    if set.twofa_pending.is_empty() {
        return Resp::err(400, "请先生成密钥");
    }
    if !verify_totp(&set.twofa_pending, &req.code, OffsetDateTime::now_utc()) {
        return Resp::err(400, "验证码不正确");
    }
    let codes = new_recovery_codes(RECOVERY_CODE_COUNT);
    let hashes: Vec<String> = codes.iter().map(|c| srv.store.hash_recovery_code(c)).collect();
    if let Err(e) = srv.store.enable_two_fa(&set.twofa_pending, hashes) {
        return Resp::err(500, &e.to_string());
    }
    Resp::ok(&EnableResponse { recovery_codes: codes })
}

#[derive(Deserialize, Default)]
struct DisableRequest {
    #[serde(default)]
    password: String,
    #[serde(default)]
    code: String,
}

pub fn handle_two_fa_disable(srv: &Arc<Server>, ctx: &Ctx, _p: &Params) -> Resp {
    let req: DisableRequest = match ctx.decode_json() {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    let set = srv.store.settings();
    let mut ok = srv.verify_password(&req.password);
    if !ok && !req.code.is_empty() {
        if verify_totp(&set.twofa_secret, &req.code, OffsetDateTime::now_utc()) {
            ok = true;
        } else {
            let h = srv.store.hash_recovery_code(&req.code);
            if srv.store.consume_recovery_hash(&h) {
                ok = true;
            }
        }
    }
    if !ok {
        return Resp::err(401, "身份校验失败");
    }
    if let Err(e) = srv.store.disable_two_fa() {
        return Resp::err(500, &e.to_string());
    }
    Resp::ok(&serde_json::json!({"ok": true}))
}

pub fn handle_two_fa_recovery(srv: &Arc<Server>, ctx: &Ctx, _p: &Params) -> Resp {
    let req: PasswordOnlyRequest = match ctx.decode_json() {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    if !srv.verify_password(&req.password) {
        return Resp::err(401, "当前密码错误");
    }
    if !srv.store.settings().twofa_enabled {
        return Resp::err(400, "尚未启用两步验证");
    }
    let codes = new_recovery_codes(RECOVERY_CODE_COUNT);
    let hashes: Vec<String> = codes.iter().map(|c| srv.store.hash_recovery_code(c)).collect();
    if let Err(e) = srv.store.replace_recovery_hashes(hashes) {
        return Resp::err(500, &e.to_string());
    }
    Resp::ok(&EnableResponse { recovery_codes: codes })
}
