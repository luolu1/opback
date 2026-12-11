//! The central management panel: an HTTP API used by both the web UI and the
//! agents, plus the embedded single-page UI.

pub mod api_admin;
pub mod api_agent;
pub mod api_auth;
pub mod api_install;
pub mod api_openlist;
pub mod api_twofa;
pub mod http;
pub mod notify;
pub mod ratelimit;
pub mod server;
pub mod totp;
pub mod tg_status;
pub mod ui;
pub mod util;

/// Panel version shown in the UI (injected at release build time).
pub fn version() -> &'static str {
    env!("OPBACK_BUILD_VERSION")
}
