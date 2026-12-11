//! Panel-wide configuration persisted inside the store document.

use opback_types::{AgentConfig, TelegramSettings};
use serde::{Deserialize, Serialize};

fn is_zero_i64(v: &i64) -> bool {
    *v == 0
}

/// Panel-wide settings.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Settings {
    #[serde(default)]
    pub admin_user: String,
    #[serde(default)]
    pub admin_salt: String,
    #[serde(default)]
    pub admin_pass_hash: String,
    #[serde(default)]
    pub session_secret: String,
    #[serde(default)]
    pub enroll_token: String,
    #[serde(default)]
    pub openlist: AgentConfig,
    #[serde(default)]
    pub telegram: TelegramSettings,
    #[serde(default)]
    pub sync_interval: i64,
    #[serde(default)]
    pub max_runs: i64,

    /// Turns on TOTP second-factor authentication for the admin account.
    /// `two_fa_secret` holds the base32 seed once enabled; `two_fa_pending`
    /// holds a not-yet-confirmed seed during enrolment.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub twofa_enabled: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub twofa_secret: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub twofa_pending: String,
    /// One-way hashes (HMAC-SHA256 keyed by the session secret) of the
    /// one-time recovery codes issued when 2FA was enabled.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub recovery_hashes: Vec<String>,
    /// Bumped whenever the admin credentials change; signed session cookies
    /// carry the epoch so old sessions stop working.
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub session_epoch: i64,
}

/// Go's `omitempty` drops zero-valued struct fields only when they are
/// pointers/slices/maps; `settings.two_fa_enabled` is a plain bool with
/// `json:"twofa_enabled,omitempty"`, so false is omitted.
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_json_matches_go_field_names() {
        let s = Settings {
            admin_user: "admin".into(),
            session_secret: "s".into(),
            ..Default::default()
        };
        let js = serde_json::to_string(&s).unwrap();
        assert!(js.contains("\"admin_user\":\"admin\""));
        assert!(js.contains("\"session_secret\":\"s\""));
        // twofa_enabled false + omitempty -> omitted.
        assert!(!js.contains("twofa_enabled"));
        assert!(!js.contains("session_epoch"));
    }

    #[test]
    fn settings_parse_go_document() {
        let raw = r#"{
          "admin_user":"admin","admin_salt":"00","admin_pass_hash":"pbkdf2$210000$ff",
          "session_secret":"sec","sync_interval":15,"max_runs":1000,
          "openlist":{"base_url":"http://ol","username":"u","password":"p"},
          "telegram":{"enabled":true,"bot_token":"t","chat_id":"1","notify_success":true,"notify_failure":true},
          "twofa_enabled":true,"twofa_secret":"S","recovery_hashes":["A"],"session_epoch":3
        }"#;
        let s: Settings = serde_json::from_str(raw).unwrap();
        assert_eq!(s.admin_user, "admin");
        assert!(s.twofa_enabled);
        assert_eq!(s.recovery_hashes, vec!["A".to_string()]);
        assert_eq!(s.session_epoch, 3);
        assert_eq!(s.openlist.base_url, "http://ol");
        assert!(s.telegram.enabled);
    }
}
