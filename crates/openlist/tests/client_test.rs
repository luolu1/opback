//! Protocol-level tests against a local tiny_http server.

use opback_openlist::{Cancel, Client, PutOptions};
use std::io::{Cursor, Read};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

#[derive(Clone, Debug)]
struct Recorded {
    method: String,
    url: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Recorded {
    fn header(&self, name: &str) -> Option<String> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.clone())
    }
    fn json(&self) -> serde_json::Value {
        serde_json::from_slice(&self.body).unwrap_or(serde_json::Value::Null)
    }
}

struct Srv {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    log: Arc<Mutex<Vec<Recorded>>>,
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

/// Starts a local server routing requests through `router`.
fn start_server<F>(router: F) -> Srv
where
    F: Fn(&Recorded) -> (u16, String) + Send + Sync + 'static,
{
    let server = tiny_http::Server::http("127.0.0.1:0").expect("bind test server");
    let addr = server.server_addr().to_ip().expect("ip addr");
    let stop = Arc::new(AtomicBool::new(false));
    let log: Arc<Mutex<Vec<Recorded>>> = Arc::new(Mutex::new(Vec::new()));
    let stop2 = stop.clone();
    let log2 = log.clone();
    let router = Arc::new(router);
    let handle = thread::spawn(move || {
        while !stop2.load(Ordering::SeqCst) {
            let mut req = match server.recv_timeout(Duration::from_millis(50)) {
                Ok(Some(req)) => req,
                _ => continue,
            };
            let method = req.method().as_str().to_string();
            let url = req.url().to_string();
            let headers = req
                .headers()
                .iter()
                .map(|h| (h.field.as_str().to_string(), h.value.as_str().to_string()))
                .collect::<Vec<_>>();
            let mut body = Vec::new();
            {
                let reader = req.as_reader();
                let _ = reader.take(16 << 20).read_to_end(&mut body);
            }
            let rec = Recorded { method, url, headers, body };
            let (status, text) = router(&rec);
            log2.lock().unwrap().push(rec);
            let resp = tiny_http::Response::from_string(text)
                .with_status_code(status)
                .with_header(
                    tiny_http::Header::from_bytes(&b"Content-Type"[..], &b"application/json"[..])
                        .unwrap(),
                );
            let _ = req.respond(resp);
        }
    });
    Srv { addr, stop, log, handle: Some(handle) }
}

fn base(addr: SocketAddr) -> String {
    format!("http://{}", addr)
}

#[test]
fn login_then_list_paginates_and_sets_auth() {
    let srv = start_server(|r| match r.url.as_str() {
        "/api/auth/login" => {
            assert_eq!(r.json()["username"], "u");
            assert_eq!(r.json()["password"], "p");
            (200, r#"{"code":200,"message":"success","data":{"token":"tok"}}"#.to_string())
        }
        "/api/fs/list" => {
            let page = r.json()["page"].as_i64().unwrap();
            assert_eq!(r.json()["per_page"].as_i64().unwrap(), 100);
            let refresh = r.json()["refresh"].as_bool().unwrap();
            if page == 1 {
                assert!(refresh, "page 1 should request refresh");
                let items: Vec<serde_json::Value> = (0..100)
                    .map(|i| serde_json::json!({"name": format!("f{}", i), "size": i, "is_dir": false}))
                    .collect();
                (200, serde_json::json!({"code":200,"data":{"content":items,"total":150,"write":true,"provider":"local"}}).to_string())
            } else {
                assert!(!refresh, "later pages must not request refresh");
                assert_eq!(page, 2);
                let items: Vec<serde_json::Value> = (100..150)
                    .map(|i| serde_json::json!({"name": format!("f{}", i), "size": i, "is_dir": false}))
                    .collect();
                (200, serde_json::json!({"code":200,"data":{"content":items,"total":150}}).to_string())
            }
        }
        other => panic!("unexpected {}", other),
    });

    let c = Client::new(&base(srv.addr), "u", "p");
    let res = c.list("/docs", true).unwrap();
    assert_eq!(res.content.len(), 150);
    assert_eq!(res.total, 150);
    assert!(res.write);
    assert_eq!(res.provider, "local");
    assert_eq!(res.content[0].name, "f0");
    assert_eq!(res.content[149].name, "f149");

    let log = srv.log.lock().unwrap();
    let list_calls: Vec<_> = log.iter().filter(|r| r.url == "/api/fs/list").collect();
    assert_eq!(list_calls.len(), 2);
    for call in list_calls {
        assert_eq!(call.header("Authorization").as_deref(), Some("tok"));
    }
}

#[test]
fn re_login_on_http_401_and_retry() {
    let logins = Arc::new(AtomicUsize::new(0));
    let gets = Arc::new(AtomicUsize::new(0));
    let logins2 = logins.clone();
    let gets2 = gets.clone();
    let srv = start_server(move |r| match r.url.as_str() {
        "/api/auth/login" => {
            let n = logins2.fetch_add(1, Ordering::SeqCst) + 1;
            (200, serde_json::json!({"code":200,"data":{"token": format!("tok{}", n)}}).to_string())
        }
        "/api/fs/get" => {
            let n = gets2.fetch_add(1, Ordering::SeqCst) + 1;
            if n == 1 {
                (401, r#"{"code":401,"message":"token expired"}"#.to_string())
            } else {
                assert_eq!(r.header("Authorization").as_deref(), Some("tok2"));
                (200, r#"{"code":200,"data":{"name":"file.txt","size":42,"is_dir":false}}"#.to_string())
            }
        }
        other => panic!("unexpected {}", other),
    });

    let c = Client::new(&base(srv.addr), "u", "p");
    let obj = c.get("/file.txt").unwrap();
    assert_eq!(obj.name, "file.txt");
    assert_eq!(obj.size, 42);
    assert_eq!(logins.load(Ordering::SeqCst), 2);
    assert_eq!(gets.load(Ordering::SeqCst), 2);
}

#[test]
fn re_login_on_envelope_401_and_retry() {
    let gets = Arc::new(AtomicUsize::new(0));
    let gets2 = gets.clone();
    let srv = start_server(move |r| match r.url.as_str() {
        "/api/auth/login" => (200, r#"{"code":200,"data":{"token":"t"}}"#.to_string()),
        "/api/fs/get" => {
            let n = gets2.fetch_add(1, Ordering::SeqCst) + 1;
            if n == 1 {
                // HTTP 200 but OpenList envelope code 401: still an auth failure.
                (200, r#"{"code":401,"message":"token expired"}"#.to_string())
            } else {
                (200, r#"{"code":200,"data":{"name":"ok.txt","size":1,"is_dir":false}}"#.to_string())
            }
        }
        other => panic!("unexpected {}", other),
    });

    let c = Client::new(&base(srv.addr), "u", "p");
    let obj = c.get("/ok.txt").unwrap();
    assert_eq!(obj.name, "ok.txt");
    assert_eq!(gets.load(Ordering::SeqCst), 2);
}

#[test]
fn put_sends_content_length_headers_and_body() {
    let srv = start_server(|r| match r.url.as_str() {
        "/api/auth/login" => (200, r#"{"code":200,"data":{"token":"tok"}}"#.to_string()),
        "/api/fs/put" => {
            assert_eq!(r.method, "PUT");
            assert_eq!(r.header("File-Path").as_deref(), Some("/backups/a/b%20c.txt"));
            assert_eq!(r.header("Overwrite").as_deref(), Some("true"));
            assert_eq!(r.header("Content-Type").as_deref(), Some("application/octet-stream"));
            assert_eq!(r.header("X-File-Md5").as_deref(), Some("d41d8cd98f00b204e9800998ecf8427e"));
            // Proves ureq honoured our Content-Length instead of chunking.
            assert_eq!(r.header("Content-Length").as_deref(), Some("11"));
            assert_eq!(r.body, b"hello world");
            (200, r#"{"code":200,"message":"success"}"#.to_string())
        }
        other => panic!("unexpected {}", other),
    });

    let c = Client::new(&base(srv.addr), "u", "p");
    let mut reader = Cursor::new(b"hello world".to_vec());
    let opts = PutOptions {
        overwrite: true,
        last_modified: Some(time::macros::datetime!(2026-01-02 03:04:05 UTC)),
        md5: "d41d8cd98f00b204e9800998ecf8427e".to_string(),
        ..Default::default()
    };
    c.put("/backups/a/b c.txt", &mut reader, 11, &opts, &Cancel::new()).unwrap();

    let log = srv.log.lock().unwrap();
    let put = log.iter().find(|r| r.url == "/api/fs/put").unwrap();
    let millis = put.header("Last-Modified").unwrap().parse::<i64>().unwrap();
    let t = time::OffsetDateTime::from_unix_timestamp_nanos((millis as i128) * 1_000_000).unwrap();
    assert_eq!(t, time::macros::datetime!(2026-01-02 03:04:05 UTC));
}

#[test]
fn put_aborts_when_cancelled() {
    let srv = start_server(|r| match r.url.as_str() {
        "/api/auth/login" => (200, r#"{"code":200,"data":{"token":"tok"}}"#.to_string()),
        _ => (200, r#"{"code":200}"#.to_string()),
    });
    let c = Client::new(&base(srv.addr), "u", "p");
    let cancel = Cancel::new();
    cancel.cancel();
    let mut reader = Cursor::new(b"hello world".to_vec());
    let err = c
        .put("/x.txt", &mut reader, 11, &PutOptions::default(), &cancel)
        .unwrap_err();
    assert!(err.to_string().contains("cancelled"), "got: {}", err);
}

#[test]
fn mkdir_treats_exists_as_success() {
    let srv = start_server(|r| match r.url.as_str() {
        "/api/auth/login" => (200, r#"{"code":200,"data":{"token":"tok"}}"#.to_string()),
        "/api/fs/mkdir" => (500, r#"{"code":500,"message":"file already exists"}"#.to_string()),
        other => panic!("unexpected {}", other),
    });
    let c = Client::new(&base(srv.addr), "u", "p");
    c.mkdir("/docs/sub").unwrap();
    let log = srv.log.lock().unwrap();
    let mkdir = log.iter().find(|r| r.url == "/api/fs/mkdir").unwrap();
    assert_eq!(mkdir.json()["path"], "/docs/sub");
}

#[test]
fn ensure_dir_creates_each_component() {
    let srv = start_server(|r| match r.url.as_str() {
        "/api/auth/login" => (200, r#"{"code":200,"data":{"token":"tok"}}"#.to_string()),
        "/api/fs/mkdir" => (200, r#"{"code":200}"#.to_string()),
        other => panic!("unexpected {}", other),
    });
    let c = Client::new(&base(srv.addr), "u", "p");
    c.ensure_dir("/backups/web1/daily").unwrap();
    let log = srv.log.lock().unwrap();
    let paths: Vec<String> = log
        .iter()
        .filter(|r| r.url == "/api/fs/mkdir")
        .map(|r| r.json()["path"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(paths, vec!["/backups", "/backups/web1", "/backups/web1/daily"]);
}

#[test]
fn remove_and_move_send_expected_bodies() {
    let srv = start_server(|r| match r.url.as_str() {
        "/api/auth/login" => (200, r#"{"code":200,"data":{"token":"tok"}}"#.to_string()),
        "/api/fs/remove" => {
            assert_eq!(r.json()["dir"], "/docs");
            assert_eq!(r.json()["names"][0], "a.txt");
            (200, r#"{"code":200}"#.to_string())
        }
        "/api/fs/move" => {
            assert_eq!(r.json()["src_dir"], "/docs");
            assert_eq!(r.json()["dst_dir"], "/trash");
            assert_eq!(r.json()["names"][0], "a.txt");
            (200, r#"{"code":200}"#.to_string())
        }
        "/api/fs/remove_empty_directory" => {
            assert_eq!(r.json()["src_dir"], "/docs");
            (200, r#"{"code":200}"#.to_string())
        }
        other => panic!("unexpected {}", other),
    });
    let c = Client::new(&base(srv.addr), "u", "p");
    c.remove("/docs", &["a.txt".to_string()]).unwrap();
    c.move_names("/docs", "/trash", &["a.txt".to_string()]).unwrap();
    c.remove_empty_dirs("/docs").unwrap();
    // Moving nothing is a no-op.
    c.move_names("/docs", "/trash", &[]).unwrap();
}

#[test]
fn api_error_surfaces_message() {
    let srv = start_server(|r| match r.url.as_str() {
        "/api/auth/login" => (200, r#"{"code":200,"data":{"token":"tok"}}"#.to_string()),
        "/api/fs/list" => (200, r#"{"code":500,"message":"boom"}"#.to_string()),
        other => panic!("unexpected {}", other),
    });
    let c = Client::new(&base(srv.addr), "u", "p");
    let err = c.list("/x", false).unwrap_err();
    assert!(err.to_string().contains("boom"), "got: {}", err);
}
