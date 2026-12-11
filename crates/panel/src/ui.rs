//! The embedded single-page UI.

/// Embedded assets, byte-identical to `internal/panel/web`.
pub static INDEX_HTML: &[u8] = include_bytes!("../../../internal/panel/web/index.html");
pub static APP_JS: &[u8] = include_bytes!("../../../internal/panel/web/app.js");
pub static STYLE_CSS: &[u8] = include_bytes!("../../../internal/panel/web/style.css");

use crate::http::Resp;

/// Serves an embedded asset by URL path. Unknown paths fall back to
/// index.html so client-side routing works.
pub fn serve(path: &str) -> Resp {
    let p = path.trim_start_matches('/');
    let (body, ctype) = match p {
        "app.js" => (APP_JS, "application/javascript; charset=utf-8"),
        "style.css" => (STYLE_CSS, "text/css; charset=utf-8"),
        "index.html" | "" => (INDEX_HTML, "text/html; charset=utf-8"),
        _ => (INDEX_HTML, "text/html; charset=utf-8"),
    };
    Resp {
        status: 200,
        headers: vec![
            ("Content-Type".into(), ctype.into()),
            // Browsers otherwise cache app.js/style.css heuristically and can
            // keep showing the previous release after an upgrade.
            ("Cache-Control".into(), "no-cache".into()),
        ],
        body: body.to_vec(),
    }
}
