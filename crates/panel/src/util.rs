//! Small shared helpers.

use opback_store::ct_eq;

/// A fresh random agent token.
pub fn new_token() -> String {
    opback_store::random_hex(24)
}

/// Constant-time string comparison.
pub fn constant_time_equal(a: &str, b: &str) -> bool {
    ct_eq(a.as_bytes(), b.as_bytes())
}

/// Percent-decodes a URL component, treating '+' as a space.
pub fn url_decode(s: &str) -> String {
    let replaced: String = s.replace('+', " ");
    percent_encoding::percent_decode_str(&replaced).decode_utf8_lossy().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_decoding() {
        assert_eq!(url_decode("a%20b"), "a b");
        assert_eq!(url_decode("a+b"), "a b");
        assert_eq!(url_decode("%E4%B8%AD"), "中");
        assert_eq!(url_decode("plain"), "plain");
    }
}
