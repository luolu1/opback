//! End-to-end backup tests against a miniature in-memory OpenList server.

use opback_agent::backup::{run_backup, Stats};
use opback_agent::manifest::Manifest;
use opback_openlist::{Cancel, Client};
use opback_types::Job;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;
use time::OffsetDateTime;

#[derive(Default)]
struct Fake {
    files: HashMap<String, Vec<u8>>,
    puts: Vec<String>,
    mkdirs: Vec<String>,
    moves: Vec<(String, String, String)>,
    removes: Vec<(String, String)>,
}

struct Srv {
    addr: SocketAddr,
    state: Arc<Mutex<Fake>>,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl Drop for Srv {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn list_children(files: &HashMap<String, Vec<u8>>, dir: &str) -> Vec<Value> {
    let base = if dir == "/" { "/".to_string() } else { format!("{}/", dir.trim_end_matches('/')) };
    let mut file_names: HashSet<String> = HashSet::new();
    let mut dir_names: HashSet<String> = HashSet::new();
    for k in files.keys() {
        let Some(rest) = k.strip_prefix(&base) else { continue };
        if rest.is_empty() {
            continue;
        }
        match rest.split_once('/') {
            Some((seg, _)) => {
                dir_names.insert(seg.to_string());
            }
            None => {
                file_names.insert(rest.to_string());
            }
        }
    }
    let mut out = Vec::new();
    for d in dir_names {
        out.push(json!({"name": d, "size": 0, "is_dir": true}));
    }
    for f in file_names {
        let size = files.get(&format!("{}{}", base, f)).map(|b| b.len()).unwrap_or(0);
        out.push(json!({"name": f, "size": size, "is_dir": false}));
    }
    out
}

fn start_fake(initial: Fake) -> Srv {
    let server = tiny_http::Server::http("127.0.0.1:0").expect("bind");
    let addr = server.server_addr().to_ip().expect("ip");
    let state = Arc::new(Mutex::new(initial));
    let stop = Arc::new(AtomicBool::new(false));
    let state2 = Arc::clone(&state);
    let stop2 = Arc::clone(&stop);
    let handle = thread::spawn(move || {
        while !stop2.load(Ordering::SeqCst) {
            let mut req = match server.recv_timeout(Duration::from_millis(50)) {
                Ok(Some(r)) => r,
                _ => continue,
            };
            let url = req.url().to_string();
            let method = req.method().as_str().to_string();
            let mut body = Vec::new();
            {
                let reader = req.as_reader();
                let _ = reader.take(64 << 20).read_to_end(&mut body);
            }
            let mut st = state2.lock().unwrap();
            let reply: Value = match (method.as_str(), url.as_str()) {
                ("POST", "/api/auth/login") => json!({"code":200,"data":{"token":"tok"}}),
                ("POST", "/api/fs/mkdir") => {
                    let p = serde_json::from_slice::<Value>(&body).unwrap()["path"].as_str().unwrap().to_string();
                    st.mkdirs.push(p);
                    json!({"code":200})
                }
                ("PUT", "/api/fs/put") => {
                    // Filename travels in a header; use the fake's own record via
                    // a side channel: the test passes it through the File-Path header.
                    let path = req
                        .headers()
                        .iter()
                        .find(|h| h.field.as_str().as_str().eq_ignore_ascii_case("File-Path"))
                        .map(|h| h.value.as_str().to_string())
                        .unwrap_or_default();
                    // Save raw (encoded) path; tests assert on it.
                    st.puts.push(path.clone());
                    st.files.insert(path, body.clone());
                    json!({"code":200})
                }
                ("POST", "/api/fs/list") => {
                    let v: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                    let dir = v["path"].as_str().unwrap_or("/");
                    let content = list_children(&st.files, dir);
                    json!({"code":200,"data":{"content":content,"total":content.len(),"write":true,"provider":"fake"}})
                }
                ("POST", "/api/fs/get") => {
                    let v: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                    let p = v["path"].as_str().unwrap_or("");
                    let prefix = format!("{}/", p.trim_end_matches('/'));
                    let is_dir = p == "/" || st.files.keys().any(|k| k.starts_with(&prefix));
                    json!({"code":200,"data":{"name":p,"is_dir":is_dir,"size":0}})
                }
                ("POST", "/api/fs/move") => {
                    let v: Value = serde_json::from_slice::<Value>(&body).unwrap();
                    let src = v["src_dir"].as_str().unwrap_or("");
                    let dst = v["dst_dir"].as_str().unwrap_or("");
                    for name in v["names"].as_array().cloned().unwrap_or_default() {
                        let name = name.as_str().unwrap().to_string();
                        let old = format!("{}/{}", src.trim_end_matches('/'), name);
                        if let Some(bytes) = st.files.remove(&old) {
                            let new = format!("{}/{}", dst.trim_end_matches('/'), name);
                            st.files.insert(new.clone(), bytes);
                            st.moves.push((src.to_string(), dst.to_string(), name));
                        }
                    }
                    json!({"code":200})
                }
                ("POST", "/api/fs/remove") => {
                    let v: Value = serde_json::from_slice::<Value>(&body).unwrap();
                    let dir = v["dir"].as_str().unwrap_or("");
                    for name in v["names"].as_array().cloned().unwrap_or_default() {
                        let name = name.as_str().unwrap().to_string();
                        st.files.remove(&format!("{}/{}", dir.trim_end_matches('/'), name));
                        st.removes.push((dir.to_string(), name));
                    }
                    json!({"code":200})
                }
                ("POST", "/api/fs/remove_empty_directory") => json!({"code":200}),
                _ => json!({"code":404,"message":"not found"}),
            };
            drop(st);
            let resp = tiny_http::Response::from_string(reply.to_string())
                .with_status_code(200)
                .with_header(tiny_http::Header::from_bytes(&b"Content-Type"[..], &b"application/json"[..]).unwrap());
            let _ = req.respond(resp);
        }
    });
    Srv { addr, state, stop, handle: Some(handle) }
}

fn base(addr: SocketAddr) -> String {
    format!("http://{}", addr)
}

/// Creates a temp source tree: <dir>/src/{a.txt, sub/b.txt, sub/nested.txt}.
fn make_source(name: &str) -> std::path::PathBuf {
    let parent = std::env::temp_dir().join(format!("opback-agent-e2e-{}", name));
    let _ = std::fs::remove_dir_all(&parent);
    let src = parent.join("src");
    std::fs::create_dir_all(src.join("sub")).unwrap();
    std::fs::write(src.join("a.txt"), b"alpha").unwrap();
    std::fs::write(src.join("sub/b.txt"), b"bravo").unwrap();
    std::fs::write(src.join("sub/nested.txt"), b"charlie").unwrap();
    src
}

fn job_for(src: &std::path::Path) -> Job {
    Job {
        id: "job_1".into(),
        name: "web".into(),
        node_id: "n".into(),
        openlist_id: String::new(),
        source: src.to_string_lossy().to_string(),
        dest: "/backups".into(),
        interval: 0,
        enabled: true,
        options: Default::default(),
        created_at: OffsetDateTime::now_utc(),
        updated_at: OffsetDateTime::now_utc(),
    }
}

fn state_dir(name: &str) -> String {
    let d = std::env::temp_dir().join(format!("opback-agent-e2e-state-{}", name));
    let _ = std::fs::remove_dir_all(&d);
    d.to_string_lossy().to_string()
}

#[test]
fn full_backup_uploads_every_file() {
    let src = make_source("full");
    let srv = start_fake(Fake::default());
    let client = Client::new(&base(srv.addr), "u", "p");
    let sd = state_dir("full");
    let mf = Manifest::load(&sd, "job_1").unwrap();
    let job = job_for(&src);

    let (stats, errs) = run_backup(&client, &job, &mf, &Cancel::new(), &|_| {}, &|_| {});
    assert!(errs.is_empty(), "unexpected errors: {:?}", errs);
    assert_eq!(stats.files_total, 3);
    assert_eq!(stats.files_done, 3);
    assert_eq!(stats.files_failed, 0);
    assert_eq!(stats.bytes_done, 5 + 5 + 7);
    assert_eq!(stats.bytes_total, 5 + 5 + 7);

    let st = srv.state.lock().unwrap();
    // Destination root is /backups/<basename of source> = /backups/src.
    assert!(st.files.contains_key("/backups/src/a.txt"));
    assert_eq!(st.files["/backups/src/a.txt"], b"alpha");
    assert_eq!(st.files["/backups/src/sub/b.txt"], b"bravo");
    assert_eq!(st.files["/backups/src/sub/nested.txt"], b"charlie");
    // Sub-directory was created via mkdir, and ensure_dir created parents.
    assert!(st.mkdirs.iter().any(|p| p == "/backups/src/sub"));
    assert!(st.mkdirs.iter().any(|p| p == "/backups"));
    assert!(st.mkdirs.iter().any(|p| p == "/backups/src"));
}

#[test]
fn incremental_second_run_skips_unchanged_files() {
    let src = make_source("incremental");
    let srv = start_fake(Fake::default());
    let client = Client::new(&base(srv.addr), "u", "p");
    let sd = state_dir("incremental");
    let mf = Manifest::load(&sd, "job_1").unwrap();
    let mut job = job_for(&src);
    job.options.incremental = true;

    let (s1, e1) = run_backup(&client, &job, &mf, &Cancel::new(), &|_| {}, &|_| {});
    assert!(e1.is_empty());
    assert_eq!(s1.files_done, 3);
    mf.save().unwrap();

    // Second run with the same source: everything is unchanged.
    let mf2 = Manifest::load(&sd, "job_1").unwrap();
    let before_puts = srv.state.lock().unwrap().puts.len();
    let (s2, e2) = run_backup(&client, &job, &mf2, &Cancel::new(), &|_| {}, &|_| {});
    assert!(e2.is_empty());
    assert_eq!(s2.files_skipped, 3);
    assert_eq!(s2.files_done, 0);
    assert_eq!(srv.state.lock().unwrap().puts.len(), before_puts, "no uploads expected");
}

#[test]
fn staging_copies_then_uploads_from_temp() {
    let src = make_source("staging");
    let srv = start_fake(Fake::default());
    let client = Client::new(&base(srv.addr), "u", "p");
    let sd = state_dir("staging");
    let mf = Manifest::load(&sd, "job_1").unwrap();
    let mut job = job_for(&src);
    job.options.staging = true;
    // Keep staging inside the temp dir but outside the source.
    job.options.staging_dir = std::env::temp_dir().to_string_lossy().to_string();

    let (stats, errs) = run_backup(&client, &job, &mf, &Cancel::new(), &|_| {}, &|_| {});
    assert!(errs.is_empty(), "{:?}", errs);
    assert_eq!(stats.files_done, 3);
    let st = srv.state.lock().unwrap();
    assert_eq!(st.files["/backups/src/a.txt"], b"alpha");
    // No leftover staging directory in the temp dir.
    let leftovers = std::fs::read_dir(std::env::temp_dir())
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().starts_with("opback-stage-"))
        .count();
    assert_eq!(leftovers, 0);
}

#[test]
fn delete_extra_moves_to_trash_when_retention_set() {
    let src = make_source("trash");
    let mut initial = Fake::default();
    initial.files.insert("/backups/src/old.txt".to_string(), b"stale".to_vec());
    let srv = start_fake(initial);
    let client = Client::new(&base(srv.addr), "u", "p");
    let sd = state_dir("trash");
    let mf = Manifest::load(&sd, "job_1").unwrap();
    let mut job = job_for(&src);
    job.options.delete_extra = true;
    job.options.retention_days = 7;

    let (stats, errs) = run_backup(&client, &job, &mf, &Cancel::new(), &|_| {}, &|_| {});
    assert!(errs.is_empty(), "{:?}", errs);
    assert_eq!(stats.files_done, 3);

    let st = srv.state.lock().unwrap();
    assert!(!st.files.contains_key("/backups/src/old.txt"), "extra should be gone");
    let trashed: Vec<&String> = st
        .files
        .keys()
        .filter(|k| k.starts_with("/backups/src/.olb-trash/") && k.ends_with("/old.txt"))
        .collect();
    assert_eq!(trashed.len(), 1, "extra should be retained in trash: {:?}", st.files.keys());
    assert_eq!(st.files[trashed[0]], b"stale");
    assert!(st.moves.iter().any(|(_, _, n)| n == "old.txt"));
}

#[test]
fn delete_extra_removes_immediately_without_retention() {
    let src = make_source("delete");
    let mut initial = Fake::default();
    initial.files.insert("/backups/src/old.txt".to_string(), b"stale".to_vec());
    let srv = start_fake(initial);
    let client = Client::new(&base(srv.addr), "u", "p");
    let sd = state_dir("delete");
    let mf = Manifest::load(&sd, "job_1").unwrap();
    let mut job = job_for(&src);
    job.options.delete_extra = true;

    let (_stats, errs) = run_backup(&client, &job, &mf, &Cancel::new(), &|_| {}, &|_| {});
    assert!(errs.is_empty(), "{:?}", errs);
    let st = srv.state.lock().unwrap();
    assert!(!st.files.contains_key("/backups/src/old.txt"));
    assert!(st.removes.iter().any(|(_, n)| n == "old.txt"));
    assert!(st.moves.is_empty());
}

#[test]
fn single_file_source_uploads_under_its_name() {
    let parent = std::env::temp_dir().join("opback-agent-e2e-single");
    let _ = std::fs::remove_dir_all(&parent);
    std::fs::create_dir_all(&parent).unwrap();
    let file = parent.join("db.sqlite");
    std::fs::write(&file, b"data!").unwrap();

    let srv = start_fake(Fake::default());
    let client = Client::new(&base(srv.addr), "u", "p");
    let sd = state_dir("single");
    let mf = Manifest::load(&sd, "job_1").unwrap();
    let job = Job {
        id: "job_1".into(),
        name: "db".into(),
        node_id: "n".into(),
        openlist_id: String::new(),
        source: file.to_string_lossy().to_string(),
        dest: "/backups".into(),
        interval: 0,
        enabled: true,
        options: Default::default(),
        created_at: OffsetDateTime::now_utc(),
        updated_at: OffsetDateTime::now_utc(),
    };
    let (stats, errs) = run_backup(&client, &job, &mf, &Cancel::new(), &|_| {}, &|_| {});
    assert!(errs.is_empty(), "{:?}", errs);
    assert_eq!(stats.files_total, 1);
    assert_eq!(stats.files_done, 1);
    let st = srv.state.lock().unwrap();
    assert_eq!(st.files["/backups/db.sqlite"], b"data!");
}

#[test]
fn progress_reports_monotonic_counts() {
    let src = make_source("progress");
    let srv = start_fake(Fake::default());
    let client = Client::new(&base(srv.addr), "u", "p");
    let sd = state_dir("progress");
    let mf = Manifest::load(&sd, "job_1").unwrap();
    let job = job_for(&src);
    let seen = Arc::new(Mutex::new(Vec::<Stats>::new()));
    let seen2 = Arc::clone(&seen);
    let progress = move |s: Stats| seen2.lock().unwrap().push(s);
    let (_stats, _errs) = run_backup(&client, &job, &mf, &Cancel::new(), &progress, &|_| {});
    let seen = seen.lock().unwrap();
    assert!(!seen.is_empty());
    let last = seen.last().unwrap();
    assert_eq!(last.files_done, 3);
    // The total is reported before uploads start.
    assert!(seen.iter().any(|s| s.files_total == 3));
}

#[test]
fn cancelled_run_uploads_nothing_and_reports_cancel() {
    let src = make_source("cancel");
    let srv = start_fake(Fake::default());
    let client = Client::new(&base(srv.addr), "u", "p");
    let sd = state_dir("cancel");
    let mf = Manifest::load(&sd, "job_1").unwrap();
    let job = job_for(&src);
    let cancel = Cancel::new();
    cancel.cancel();
    let (stats, errs) = run_backup(&client, &job, &mf, &cancel, &|_| {}, &|_| {});
    assert_eq!(stats.files_done, 0);
    assert!(errs.iter().any(|e| e.contains("任务已取消")));
    assert!(srv.state.lock().unwrap().puts.is_empty());
}
