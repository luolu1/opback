//! A small, blocking client for the OpenList HTTP API
//! (<https://fox.oplist.org/>). It implements exactly the subset needed by the
//! backup agent and the panel's directory browser:
//!
//! - POST /api/auth/login       authenticate and obtain a JWT
//! - POST /api/fs/list          list a directory
//! - POST /api/fs/get           stat a single file/dir
//! - POST /api/fs/mkdir         create a directory
//! - PUT  /api/fs/put           stream-upload a file
//! - POST /api/fs/move          move/rename files or directories
//! - POST /api/fs/remove        delete files or directories
//! - POST /api/fs/remove_empty_directory  recursively remove empty dirs
//!
//! Authentication uses the raw token in the `Authorization` header (no
//! "Bearer" prefix), matching OpenList's documented scheme. A rejected token,
//! whether returned as HTTP 401 or as an OpenList envelope code 401, triggers
//! a single re-login attempt.

use percent_encoding::{utf8_percent_encode, AsciiSet, CONTROLS};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::fmt;
use std::io::{Read, Seek, SeekFrom};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use time::OffsetDateTime;

/// An error carrying a human-readable OpenList message.
#[derive(Debug, Clone)]
pub struct Error(pub String);

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Error {}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Error(e.to_string())
    }
}

/// Convenience result alias.
pub type Result<T> = std::result::Result<T, Error>;

/// A single entry returned by `/api/fs/list` and `/api/fs/get`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct FsObject {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub size: i64,
    #[serde(default)]
    pub is_dir: bool,
    #[serde(default)]
    pub modified: String,
    #[serde(default)]
    pub created: String,
    #[serde(default)]
    pub sign: String,
    #[serde(default, rename = "type")]
    pub type_: i64,
}

/// The payload of a successful `/api/fs/list` call.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ListResult {
    #[serde(default)]
    pub content: Vec<FsObject>,
    #[serde(default)]
    pub total: i64,
    #[serde(default)]
    pub write: bool,
    #[serde(default)]
    pub provider: String,
}

/// Controls a single upload.
#[derive(Debug, Clone, Default)]
pub struct PutOptions {
    /// Replaces an existing destination file.
    pub overwrite: bool,
    /// Sets the destination modification time.
    pub last_modified: Option<OffsetDateTime>,
    /// MD5 / SHA1 / SHA256, when set, travel ahead of the data so supporting
    /// drivers can finish without receiving the body.
    pub md5: String,
    pub sha1: String,
    pub sha256: String,
}

/// A cooperative cancellation flag shared with in-flight uploads.
#[derive(Clone, Default)]
pub struct Cancel(Arc<AtomicBool>);

impl Cancel {
    pub fn new() -> Self {
        Self::default()
    }
    /// Requests cancellation; a blocked upload aborts at its next read.
    pub fn cancel(&self) {
        self.0.store(true, Ordering::SeqCst);
    }
    /// Wraps an externally owned flag (e.g. a signal handler's).
    pub fn from_atomic(flag: Arc<AtomicBool>) -> Self {
        Self(flag)
    }
    /// Reports whether cancellation was requested.
    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

/// Wraps a reader so a blocked PUT aborts cooperatively when the flag is set.
struct CancelReader<'a, R> {
    inner: R,
    cancel: &'a Cancel,
}

impl<R: Read> Read for CancelReader<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.cancel.is_cancelled() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "upload cancelled",
            ));
        }
        self.inner.read(buf)
    }
}

/// A reader that can be rewound so an upload can be replayed after re-login.
pub trait ReadSeek: Read + Seek {}
impl<T: Read + Seek> ReadSeek for T {}

/// The common envelope used by every OpenList endpoint.
#[derive(Debug, Clone, Default, Deserialize)]
struct ApiResponse {
    #[serde(default)]
    code: i64,
    #[serde(default)]
    message: String,
    #[serde(default)]
    data: Value,
}

/// A client talking to a single OpenList instance.
pub struct Client {
    base_url: String,
    username: String,
    password: String,
    agent: ureq::Agent,
    token: Mutex<String>,
}

impl Client {
    /// Builds a client. `base_url` may or may not include a trailing slash.
    pub fn new(base_url: &str, username: &str, password: &str) -> Self {
        Self {
            base_url: base_url.trim_end_matches('/').to_string(),
            username: username.to_string(),
            password: password.to_string(),
            // No overall timeout: uploads of large files must not time out.
            agent: ureq::Agent::new(),
            token: Mutex::new(String::new()),
        }
    }

    /// Injects a token directly, skipping the login round trip.
    pub fn set_token(&self, token: &str) {
        *self.token.lock().unwrap() = token.to_string();
    }

    fn current_token(&self) -> String {
        self.token.lock().unwrap().clone()
    }

    fn ensure_token(&self) -> Result<()> {
        if !self.current_token().is_empty() {
            return Ok(());
        }
        self.login()
    }

    /// Authenticates and caches the resulting token.
    pub fn login(&self) -> Result<()> {
        let body = json!({ "username": self.username, "password": self.password });
        let req = self
            .agent
            .request("POST", &format!("{}/api/auth/login", self.base_url))
            .set("Content-Type", "application/json");
        let resp = match req.send_string(&body.to_string()) {
            Ok(r) => r,
            Err(ureq::Error::Status(_, r)) => r,
            Err(ureq::Error::Transport(t)) => {
                return Err(Error(format!("openlist: login request: {}", t)))
            }
        };
        let status = resp.status();
        let status_text = resp.status_text().to_string();
        let raw = read_limited(resp)?;

        let env: ApiResponse = match serde_json::from_slice(&raw) {
            Ok(env) => env,
            Err(_) => {
                return Err(Error(format!(
                    "openlist: login: bad response (http {}): {}",
                    status,
                    String::from_utf8_lossy(&raw).trim()
                )))
            }
        };
        if status != 200 || env.code != 200 {
            let msg = first_non_empty(&[&env.message, &status_text]);
            return Err(Error(format!("openlist: login failed: {}", msg)));
        }
        let token = env
            .data
            .get("token")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if token.is_empty() {
            return Err(Error("openlist: login: missing token in response".to_string()));
        }
        *self.token.lock().unwrap() = token;
        Ok(())
    }

    /// One HTTP exchange, with a single re-login retry on an auth failure.
    fn execute_bytes(
        &self,
        method: &str,
        api_path: &str,
        headers: &[(&str, &str)],
        payload: Option<&[u8]>,
    ) -> Result<ApiResponse> {
        self.ensure_token()?;
        for attempt in 0..2 {
            let mut req = self
                .agent
                .request(method, &format!("{}{}", self.base_url, api_path))
                .set("Authorization", &self.current_token());
            for (k, v) in headers {
                req = req.set(k, v);
            }
            let resp = match payload {
                Some(b) => req.send_bytes(b),
                None => req.call(),
            };
            let (status, status_text, raw) = match resp {
                Ok(r) => read_exchange(r)?,
                Err(ureq::Error::Status(_, r)) => read_exchange(r)?,
                Err(ureq::Error::Transport(t)) => {
                    return Err(Error(format!("openlist: {} {}: {}", method, api_path, t)))
                }
            };

            let env = parse_envelope(&raw, status, &status_text);
            let auth_failure = status == 401 || env.code == 401;
            if auth_failure && attempt == 0 {
                *self.token.lock().unwrap() = String::new();
                self.login()?;
                continue;
            }
            return check_response(method, api_path, status, &status_text, env);
        }
        Err(Error(format!("openlist: {} {}: request failed", method, api_path)))
    }

    /// Streams a file to `dest_path`. `size` is the number of bytes to read.
    /// The reader must be seekable so the upload can be replayed after a
    /// re-login. A cancelled [`Cancel`] aborts the transfer at the next read.
    pub fn put(
        &self,
        dest_path: &str,
        reader: &mut dyn ReadSeek,
        size: i64,
        opts: &PutOptions,
        cancel: &Cancel,
    ) -> Result<()> {
        if size < 0 {
            return Err(Error(format!(
                "openlist: put {}: unknown content length",
                dest_path
            )));
        }
        if cancel.is_cancelled() {
            return Err(Error(format!("openlist: put {}: cancelled", dest_path)));
        }
        self.ensure_token()?;

        let encoded = encode_file_path(dest_path);
        let overwrite = if opts.overwrite { "true" } else { "false" };
        let mut last_modified = String::new();
        if let Some(t) = opts.last_modified {
            if t != opback_zero_time() {
                last_modified = (t.unix_timestamp_nanos() / 1_000_000).to_string();
            }
        }

        for attempt in 0..2 {
            reader
                .seek(SeekFrom::Start(0))
                .map_err(|e| Error(format!("openlist: put {}: rewind: {}", dest_path, e)))?;
            let mut req = self
                .agent
                .request("PUT", &format!("{}/api/fs/put", self.base_url))
                .set("Authorization", &self.current_token())
                .set("File-Path", &encoded)
                .set("Content-Type", "application/octet-stream")
                .set("Overwrite", overwrite)
                .set("Content-Length", &size.to_string());
            if !last_modified.is_empty() {
                req = req.set("Last-Modified", &last_modified);
            }
            if !opts.md5.is_empty() {
                req = req.set("X-File-Md5", &opts.md5);
            }
            if !opts.sha1.is_empty() {
                req = req.set("X-File-Sha1", &opts.sha1);
            }
            if !opts.sha256.is_empty() {
                req = req.set("X-File-Sha256", &opts.sha256);
            }

            let guarded = CancelReader { inner: &mut *reader, cancel };
            let resp = match req.send(guarded) {
                Ok(r) => r,
                Err(ureq::Error::Status(_, r)) => r,
                Err(ureq::Error::Transport(t)) => {
                    if cancel.is_cancelled() {
                        return Err(Error(format!("openlist: put {}: cancelled", dest_path)));
                    }
                    return Err(Error(format!("openlist: PUT /api/fs/put: {}", t)));
                }
            };
            let (status, status_text, raw) = read_exchange(resp)?;
            let env = parse_envelope(&raw, status, &status_text);
            let auth_failure = status == 401 || env.code == 401;
            if auth_failure && attempt == 0 {
                *self.token.lock().unwrap() = String::new();
                self.login()?;
                continue;
            }
            check_response("PUT", "/api/fs/put", status, &status_text, env)?;
            return Ok(());
        }
        Err(Error("openlist: PUT /api/fs/put: request failed".to_string()))
    }

    /// Returns the contents of a directory, paginating until every entry has
    /// been collected (the API caps `per_page` at 100).
    pub fn list(&self, dir: &str, refresh: bool) -> Result<ListResult> {
        const PER_PAGE: i64 = 100;
        const MAX_PAGES: i64 = 1000;

        let mut all: Vec<FsObject> = Vec::new();
        let mut first = ListResult::default();
        for page in 1..=MAX_PAGES {
            let payload = json!({
                "path": normalize(dir),
                "password": "",
                "refresh": refresh && page == 1,
                "page": page,
                "per_page": PER_PAGE,
            });
            let env = self.execute_bytes(
                "POST",
                "/api/fs/list",
                &[("Content-Type", "application/json")],
                Some(payload.to_string().as_bytes()),
            )?;
            let res: ListResult = if env.data.is_null() {
                ListResult::default()
            } else {
                serde_json::from_value(env.data)
                    .map_err(|e| Error(format!("openlist: list {}: {}", dir, e)))?
            };
            if page == 1 {
                first = res.clone();
            }
            let page_len = res.content.len() as i64;
            all.extend(res.content);
            if page_len < PER_PAGE || all.len() as i64 >= res.total {
                break;
            }
        }
        first.content = all;
        first.total = first.content.len() as i64;
        Ok(first)
    }

    /// Stats a single path.
    pub fn get(&self, path: &str) -> Result<FsObject> {
        let payload = json!({ "path": normalize(path), "password": "" });
        let env = self.execute_bytes(
            "POST",
            "/api/fs/get",
            &[("Content-Type", "application/json")],
            Some(payload.to_string().as_bytes()),
        )?;
        if env.data.is_null() {
            return Ok(FsObject::default());
        }
        serde_json::from_value(env.data).map_err(|e| Error(format!("openlist: get {}: {}", path, e)))
    }

    /// Creates a single directory. It is not an error if it already exists.
    pub fn mkdir(&self, dir: &str) -> Result<()> {
        let payload = json!({ "path": normalize(dir) });
        match self.execute_bytes(
            "POST",
            "/api/fs/mkdir",
            &[("Content-Type", "application/json")],
            Some(payload.to_string().as_bytes()),
        ) {
            Ok(_) => Ok(()),
            Err(e) if is_exists_err(&e) => Ok(()),
            Err(e) => Err(e),
        }
    }

    /// Creates every missing component of `dir`, like `mkdir -p`.
    pub fn ensure_dir(&self, dir: &str) -> Result<()> {
        let dir = normalize(dir);
        if dir == "/" {
            return Ok(());
        }
        let mut cur = String::new();
        for part in dir.trim_matches('/').split('/') {
            cur.push('/');
            cur.push_str(part);
            self.mkdir(&cur)?;
        }
        Ok(())
    }

    /// Deletes the named entries inside `dir`.
    pub fn remove(&self, dir: &str, names: &[String]) -> Result<()> {
        let payload = json!({ "dir": normalize(dir), "names": names });
        self.execute_bytes(
            "POST",
            "/api/fs/remove",
            &[("Content-Type", "application/json")],
            Some(payload.to_string().as_bytes()),
        )?;
        Ok(())
    }

    /// Relocates the named entries from `src_dir` into `dst_dir`. `dst_dir`
    /// must already exist.
    pub fn move_names(&self, src_dir: &str, dst_dir: &str, names: &[String]) -> Result<()> {
        if names.is_empty() {
            return Ok(());
        }
        let payload = json!({
            "src_dir": normalize(src_dir),
            "dst_dir": normalize(dst_dir),
            "names": names,
        });
        self.execute_bytes(
            "POST",
            "/api/fs/move",
            &[("Content-Type", "application/json")],
            Some(payload.to_string().as_bytes()),
        )?;
        Ok(())
    }

    /// Recursively deletes empty directories under `dir`.
    pub fn remove_empty_dirs(&self, dir: &str) -> Result<()> {
        let payload = json!({ "src_dir": normalize(dir) });
        self.execute_bytes(
            "POST",
            "/api/fs/remove_empty_directory",
            &[("Content-Type", "application/json")],
            Some(payload.to_string().as_bytes()),
        )?;
        Ok(())
    }

    /// Verifies the connection by logging in and listing the root directory.
    pub fn test_connection(&self) -> Result<()> {
        self.login()?;
        self.list("/", false).map(|_| ())
    }
}

// ---- helpers -------------------------------------------------------------

fn read_limited(resp: ureq::Response) -> Result<Vec<u8>> {
    let mut buf = Vec::new();
    resp.into_reader()
        .take(4 << 20)
        .read_to_end(&mut buf)
        .map_err(|e| Error(format!("openlist: read response: {}", e)))?;
    Ok(buf)
}

fn read_exchange(resp: ureq::Response) -> Result<(u16, String, Vec<u8>)> {
    let status = resp.status();
    let status_text = resp.status_text().to_string();
    let raw = read_limited(resp)?;
    Ok((status, status_text, raw))
}

/// Parses the envelope; a non-JSON body falls back to the status line.
fn parse_envelope(raw: &[u8], status: u16, status_text: &str) -> ApiResponse {
    if raw.is_empty() {
        return ApiResponse { code: status as i64, message: String::new(), data: Value::Null };
    }
    let _ = status_text;
    match serde_json::from_slice::<ApiResponse>(raw) {
        Ok(env) => env,
        Err(_) => ApiResponse {
            code: status as i64,
            message: String::from_utf8_lossy(raw).trim().to_string(),
            data: Value::Null,
        },
    }
}

fn check_response(
    method: &str,
    api_path: &str,
    status: u16,
    status_text: &str,
    env: ApiResponse,
) -> Result<ApiResponse> {
    if status == 401 || env.code == 401 {
        let msg = first_non_empty(&[&env.message, "unauthorized"]);
        return Err(Error(format!("openlist: {} {}: {}", method, api_path, msg)));
    }
    if !(200..300).contains(&status) {
        let msg = first_non_empty(&[&env.message, status_text]);
        return Err(Error(format!("openlist: {} {}: {}", method, api_path, msg)));
    }
    if env.code != 0 && env.code != 200 {
        let code = env.code.to_string();
        let msg = first_non_empty(&[&env.message, &code]);
        return Err(Error(format!("openlist: {} {}: {}", method, api_path, msg)));
    }
    Ok(env)
}

fn first_non_empty(vals: &[&str]) -> String {
    vals.iter().find(|v| !v.is_empty()).map(|v| v.to_string()).unwrap_or_default()
}

fn is_exists_err(err: &Error) -> bool {
    let msg = err.0.to_lowercase();
    msg.contains("exist") || msg.contains("already")
}

/// Cleans a path into the absolute slash form OpenList expects.
pub fn normalize(p: &str) -> String {
    if p.is_empty() {
        return "/".to_string();
    }
    // OpenList paths always use forward slashes even on Windows agents.
    let p = p.replace('\\', "/");
    let p = if p.starts_with('/') { p } else { format!("/{}", p) };
    // Lexical clean: collapse duplicate slashes, resolve "." and "..".
    let mut parts: Vec<&str> = Vec::new();
    for seg in p.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            s => parts.push(s),
        }
    }
    format!("/{}", parts.join("/"))
}

/// Escapes everything except unreserved characters and the path-safe
/// sub-delims, then re-joins the segments with '/'.
fn encode_file_path(p: &str) -> String {
    const SEG: AsciiSet = CONTROLS
        .add(b' ')
        .add(b'"')
        .add(b'#')
        .add(b'%')
        .add(b'/')
        .add(b'<')
        .add(b'>')
        .add(b'?')
        .add(b'[')
        .add(b'\\')
        .add(b']')
        .add(b'^')
        .add(b'`')
        .add(b'{')
        .add(b'|')
        .add(b'}');
    let p = normalize(p);
    let mut out = String::new();
    for seg in p.trim_matches('/').split('/') {
        out.push('/');
        out.push_str(&utf8_percent_encode(seg, &SEG).to_string());
    }
    if out.is_empty() {
        "/".to_string()
    } else {
        out
    }
}

/// The zero sentinel used by the shared model for unset times.
fn opback_zero_time() -> OffsetDateTime {
    time::macros::datetime!(0001-01-01 00:00:00 UTC)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_paths_like_go_path_clean() {
        assert_eq!(normalize(""), "/");
        assert_eq!(normalize("/"), "/");
        assert_eq!(normalize("a/b"), "/a/b");
        assert_eq!(normalize("/a//b/"), "/a/b");
        assert_eq!(normalize("/a/./b"), "/a/b");
        assert_eq!(normalize("/a/../b"), "/b");
        assert_eq!(normalize("/a/../../b"), "/b");
        assert_eq!(normalize("\\a\\b"), "/a/b");
        assert_eq!(normalize("/中文/文件.txt"), "/中文/文件.txt");
    }

    #[test]
    fn encode_file_path_keeps_separators_and_escapes_spaces() {
        assert_eq!(encode_file_path("/a/b c.txt"), "/a/b%20c.txt");
        assert_eq!(encode_file_path("/a%20b/c"), "/a%2520b/c");
        assert_eq!(encode_file_path("/中文.txt"), "/%E4%B8%AD%E6%96%87.txt");
        assert_eq!(encode_file_path("/"), "/");
    }

    #[test]
    fn exists_error_detection() {
        assert!(is_exists_err(&Error("file already exists".into())));
        assert!(is_exists_err(&Error("File Exists".into())));
        assert!(!is_exists_err(&Error("not found".into())));
    }

    #[test]
    fn cancel_flag_is_shared() {
        let c = Cancel::new();
        assert!(!c.is_cancelled());
        let c2 = c.clone();
        c2.cancel();
        assert!(c.is_cancelled());
    }
}
