//! RFC 6238 TOTP with the common authenticator defaults.

use data_encoding::BASE32_NOPAD;
use hmac::{Hmac, Mac};
use sha1::Sha1;
use time::OffsetDateTime;

/// TOTP parameters.
const TOTP_DIGITS: usize = 6;
const TOTP_PERIOD: i64 = 30;
/// How many one-time codes are issued alongside 2FA.
pub const RECOVERY_CODE_COUNT: usize = 8;

pub const TOTP_ISSUER: &str = "opback";

/// A fresh 160-bit base32 seed (no padding).
pub fn new_totp_secret() -> String {
    BASE32_NOPAD.encode(&opback_store::random_bytes(20))
}

/// Folds case and strips spaces users may introduce.
pub fn normalize_totp_secret(secret: &str) -> String {
    secret.trim().replace(' ', "").to_uppercase()
}

/// Computes the TOTP value for `secret` at time `t`.
pub fn totp_at(secret: &str, t: OffsetDateTime) -> String {
    let key = match BASE32_NOPAD.decode(normalize_totp_secret(secret).as_bytes()) {
        Ok(k) => k,
        Err(_) => return String::new(),
    };
    let counter = (t.unix_timestamp() / TOTP_PERIOD) as u64;
    let mut buf = [0u8; 8];
    buf.copy_from_slice(&counter.to_be_bytes());
    let mut mac = Hmac::<Sha1>::new_from_slice(&key).expect("HMAC accepts any key length");
    mac.update(&buf);
    let sum = mac.finalize().into_bytes();
    let off = (sum[sum.len() - 1] & 0x0f) as usize;
    let code = ((u32::from(sum[off] & 0x7f) << 24)
        | (u32::from(sum[off + 1]) << 16)
        | (u32::from(sum[off + 2]) << 8)
        | u32::from(sum[off + 3]))
        % 1_000_000;
    format!("{:0width$}", code, width = TOTP_DIGITS)
}

/// Accepts a code from the current step or its immediate neighbours,
/// tolerating small clock skew.
pub fn verify_totp(secret: &str, code: &str, t: OffsetDateTime) -> bool {
    let code = code.trim();
    if code.len() != TOTP_DIGITS || secret.is_empty() {
        return false;
    }
    for d in [-1, 0, 1] {
        let want = totp_at(secret, t + time::Duration::seconds(d * TOTP_PERIOD));
        if !want.is_empty() && opback_store::ct_eq(want.as_bytes(), code.as_bytes()) {
            return true;
        }
    }
    false
}

/// Renders the otpauth:// URI that authenticator apps scan or parse.
pub fn otpauth_url(issuer: &str, account: &str, secret: &str) -> String {
    let label = format!("{}:{}", issuer, account)
        .replace('%', "%25")
        .replace(':', "%3A")
        .replace(' ', "%20");
    format!(
        "otpauth://totp/{}?secret={}&issuer={}&algorithm=SHA1&digits={}&period={}",
        label,
        normalize_totp_secret(secret),
        issuer,
        TOTP_DIGITS,
        TOTP_PERIOD
    )
}

/// Returns n human-friendly one-time codes.
pub fn new_recovery_codes(n: usize) -> Vec<String> {
    (0..n)
        .map(|_| {
            let raw = opback_store::random_hex(8).to_uppercase()[..10].to_string();
            format!("{}-{}", &raw[..5], &raw[5..])
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use time::macros::datetime;

    // A standard RFC 6238 test vector (base32 of "12345678901234567890").
    const SECRET: &str = "GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ";

    #[test]
    fn rfc6238_vector() {
        let t = datetime!(1970-01-01 00:00:59 UTC);
        // 59/30 = step 1; the vector for SHA1 key "12345678901234567890".
        assert_eq!(totp_at(SECRET, t), "287082");
        let t = datetime!(2005-03-18 01:58:29 UTC);
        assert_eq!(totp_at(SECRET, t), "081804");
        let t = datetime!(2005-03-18 01:58:31 UTC);
        assert_eq!(totp_at(SECRET, t), "050471");
    }

    #[test]
    fn verify_accepts_neighbours_not_garbage() {
        let t = datetime!(2026-01-02 03:04:05 UTC);
        let code = totp_at(SECRET, t);
        assert!(verify_totp(SECRET, &code, t));
        assert!(verify_totp(SECRET, &totp_at(SECRET, t - time::Duration::seconds(30)), t));
        assert!(!verify_totp(SECRET, "12345", t));
        assert!(!verify_totp(SECRET, "abcdef", t));
        assert!(!verify_totp("", &code, t));
    }

    #[test]
    fn normalized_secret_tolerates_case_and_spaces() {
        assert_eq!(normalize_totp_secret(" ab cd "), "ABCD");
        assert_eq!(totp_at("gezd gnbv", datetime!(1970-01-01 00:00:59 UTC)), totp_at("GEZDGNBV", datetime!(1970-01-01 00:00:59 UTC)));
    }

    #[test]
    fn recovery_code_shape() {
        let codes = new_recovery_codes(RECOVERY_CODE_COUNT);
        assert_eq!(codes.len(), 8);
        for c in &codes {
            assert_eq!(c.len(), 11);
            assert!(c.as_bytes()[5] == b'-');
        }
        let uniq: std::collections::HashSet<_> = codes.iter().cloned().collect();
        assert_eq!(uniq.len(), 8);
    }

    #[test]
    fn otpauth_uri() {
        let u = otpauth_url("opback", "admin", "abc");
        assert!(u.starts_with("otpauth://totp/opback%3Aadmin?"));
        assert!(u.contains("secret=ABC"));
        assert!(u.contains("digits=6&period=30"));
    }
}
