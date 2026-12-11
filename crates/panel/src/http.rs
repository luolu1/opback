//! A thin request/response layer over tiny_http that mirrors what the Go
//! handlers needed: JSON bodies, query strings, cookies and helpers.

use serde::de::DeserializeOwned;
use serde::Serialize;
use std::collections::HashMap;

/// A parsed request as seen by a handler.
pub struct Ctx {
    pub method: String,
    pub path: String,
    pub query: HashMap<String, String>,
    headers: Vec<(String, String)>,
    pub remote_ip: String,
    pub body: Vec<u8>,
    pub body_too_large: bool,
}

/// Maximum accepted JSON body (matches Go's 1<<20 MaxBytesReader).
pub const MAX_BODY: usize = 1 << 20;

impl Ctx {
    /// Consumes a tiny_http request, reading (and capping) its body.
    pub fn from_tiny(req: &mut tiny_http::Request) -> Self {
        let method = req.method().as_str().to_string();
        let url = req.url().to_string();
        let (raw_path, raw_query) = match url.split_once('?') {
            Some((p, q)) => (p.to_string(), q.to_string()),
            None => (url, String::new()),
        };
        let path = crate::util::url_decode(&raw_path);
        let mut query = HashMap::new();
        for pair in raw_query.split('&') {
            if pair.is_empty() {
                continue;
            }
            let (k, v) = match pair.split_once('=') {
                Some((k, v)) => (k, v),
                None => (pair, ""),
            };
            query
                .entry(crate::util::url_decode(k))
                .or_insert_with(|| crate::util::url_decode(v));
        }
        let headers: Vec<(String, String)> = req
            .headers()
            .iter()
            .map(|h| (h.field.as_str().as_str().to_string(), h.value.as_str().to_string()))
            .collect();
        let remote_addr = req
            .remote_addr()
            .map(|a| a.to_string())
            .unwrap_or_else(|| "unknown:0".to_string());
        let mut body = Vec::new();
        let mut body_too_large = false;
        {
            use std::io::Read;
            let reader = req.as_reader();
            let mut limited = reader.take(MAX_BODY as u64 + 1);
            if limited.read_to_end(&mut body).is_err() {
                body.clear();
            }
            if body.len() > MAX_BODY {
                body.truncate(MAX_BODY);
                body_too_large = true;
            }
        }
        // The peer address without the port, like Go's clientIP.
        let remote_ip = match remote_addr.rsplit_once(':') {
            Some((ip, _)) => ip.to_string(),
            None => remote_addr,
        };
        Self { method, path, query, headers, remote_ip, body, body_too_large }
    }

    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    /// Cookie value by name (cookies arrive as a single header).
    pub fn cookie(&self, name: &str) -> Option<String> {
        let raw = self.header("Cookie")?;
        for part in raw.split(';') {
            let part = part.trim();
            if let Some((k, v)) = part.split_once('=') {
                if k.trim() == name {
                    return Some(v.trim().to_string());
                }
            }
        }
        None
    }

    pub fn query_get(&self, key: &str) -> Option<&str> {
        self.query.get(key).map(|s| s.as_str())
    }

    /// Decodes the JSON body, returning a 400 response on failure.
    pub fn decode_json<T: DeserializeOwned>(&self) -> Result<T, Resp> {
        if self.body_too_large {
            return Err(Resp::err(400, "invalid JSON body: http: request body too large"));
        }
        serde_json::from_slice(&self.body)
            .map_err(|e| Resp::err(400, &format!("invalid JSON body: {}", e)))
    }
}

/// An HTTP response.
pub struct Resp {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Resp {
    pub fn json<T: Serialize>(status: u16, v: &T) -> Self {
        let mut body = serde_json::to_vec(v).unwrap_or_else(|_| b"{}".to_vec());
        body.push(b'\n');
        Self {
            status,
            headers: vec![("Content-Type".into(), "application/json; charset=utf-8".into())],
            body,
        }
    }

    pub fn ok<T: Serialize>(v: &T) -> Self {
        Self::json(200, v)
    }

    pub fn err(status: u16, msg: &str) -> Self {
        #[derive(serde::Serialize)]
        struct E<'a> {
            error: &'a str,
        }
        Self::json(status, &E { error: msg })
    }

    pub fn text(status: u16, content_type: &str, body: &str) -> Self {
        Self {
            status,
            headers: vec![("Content-Type".into(), content_type.to_string())],
            body: body.as_bytes().to_vec(),
        }
    }

    pub fn not_found() -> Self {
        Self::text(404, "text/plain; charset=utf-8", "404 page not found\n")
    }

    pub fn header(mut self, k: &str, v: &str) -> Self {
        self.headers.push((k.to_string(), v.to_string()));
        self
    }

    /// Writes the response onto a tiny_http request (headers, then body).
    pub fn apply(self, req: tiny_http::Request) {
        let mut response = tiny_http::Response::from_data(self.body).with_status_code(self.status);
        for (k, v) in self.headers {
            if let Ok(h) = tiny_http::Header::from_bytes(k.as_bytes(), v.as_bytes()) {
                response = response.with_header(h);
            }
        }
        let _ = req.respond(response);
    }
}
