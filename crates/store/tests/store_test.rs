use opback_types::{zero_time, Notification, Run, TelegramSettings, AgentConfig, TRIGGER_MANUAL};
use opback_store::Store;
use std::fs;
use time::OffsetDateTime;

fn temp_store(name: &str) -> (Store, std::path::PathBuf) {
    let dir = std::env::temp_dir().join(format!("opback-store-test-{}", name));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join("store.json");
    (opback_store::open(&path).unwrap(), dir)
}

fn run(id: &str, started: OffsetDateTime) -> Run {
    Run {
        id: id.into(),
        job_id: "job_x".into(),
        job_name: "j".into(),
        node_id: "n".into(),
        node_name: String::new(),
        openlist_name: String::new(),
        source: String::new(),
        dest: String::new(),
        status: "success".into(),
        trigger: TRIGGER_MANUAL.into(),
        started_at: started,
        finished_at: started,
        files_total: 0,
        files_done: 0,
        files_skipped: 0,
        files_failed: 0,
        bytes_total: 0,
        bytes_done: 0,
        message: String::new(),
        log: vec![],
    }
}

#[test]
fn fresh_store_writes_defaults_and_secret() {
    let (s, dir) = temp_store("fresh");
    let set = s.settings();
    assert_eq!(set.admin_user, "admin");
    assert_eq!(set.sync_interval, 15);
    assert_eq!(set.max_runs, 1000);
    assert!(set.session_secret.len() >= 64);
    // Written to disk with the Go field layout.
    let raw = fs::read_to_string(dir.join("store.json")).unwrap();
    assert!(raw.contains("\"admin_user\": \"admin\""));
    assert!(raw.contains("\"sync_interval\": 15"));
    // Atomic save left no temp files behind.
    let mut leftovers = fs::read_dir(&dir).unwrap().filter_map(|e| e.ok());
    assert!(leftovers.all(|e| e.file_name().to_string_lossy() == "store.json"));
    // File is owner-only.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(dir.join("store.json")).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
}

#[test]
fn default_admin_password_verifies_with_go_parameters() {
    let (s, _dir) = temp_store("pw");
    let set = s.settings();
    // The Go panel creates admin/admin by default.
    assert!(opback_store::verify_password_hash("admin", &set.admin_salt, &set.admin_pass_hash));
    assert!(!opback_store::verify_password_hash("wrong", &set.admin_salt, &set.admin_pass_hash));
    assert!(s.check_admin("admin", "admin"));
    assert!(!s.check_admin("admin", "nope"));
    assert!(!s.check_admin("other", "admin"));
}

#[test]
fn legacy_hash_upgrades_after_successful_login() {
    let (s, _dir) = temp_store("legacy");
    // Simulate the pre-PBKDF2 storage: hex(sha256(salt + NUL + password)).
    let salt = "0011".to_string();
    let legacy = {
        use sha2::{Digest, Sha256};
        let mut h = Sha256::new();
        h.update(salt.as_bytes());
        h.update(b"\x00");
        h.update(b"admin");
        hex::encode(h.finalize())
    };
    s.update_settings(|st| {
        st.admin_salt = salt;
        st.admin_pass_hash = legacy.clone();
    })
    .unwrap();
    let set = s.settings();
    assert!(set.admin_pass_hash.starts_with("pbkdf2") == false);
    assert!(s.check_admin("admin", "admin"));
    let set = s.settings();
    assert!(set.admin_pass_hash.starts_with("pbkdf2$210000$"));
    // The new hash still verifies.
    assert!(opback_store::verify_password_hash("admin", &set.admin_salt, &set.admin_pass_hash));
}

#[test]
fn set_admin_password_bumps_epoch() {
    let (s, _dir) = temp_store("epoch");
    let e0 = s.settings().session_epoch;
    s.set_admin_password("admin", "newpass").unwrap();
    let set = s.settings();
    assert_eq!(set.session_epoch, e0 + 1);
    assert!(s.check_admin("admin", "newpass"));
    assert!(!s.check_admin("admin", "admin"));
}

#[test]
fn recovery_codes_hash_keyed_by_secret_and_consume_once() {
    let (s, _dir) = temp_store("recovery");
    let h1 = s.hash_recovery_code("abcd-efgh");
    let h2 = s.hash_recovery_code("ABCD EFGH"); // normalizes the same
    assert_eq!(h1, h2);
    s.replace_recovery_hashes(vec![h1.clone()]).unwrap();
    assert!(s.consume_recovery_hash(&h1));
    assert!(!s.consume_recovery_hash(&h1)); // single use
}

#[test]
fn nodes_crud_and_ordering() {
    let (s, _dir) = temp_store("nodes");
    let a = s.create_node("a", "host-a", "linux", "amd64", "v1").unwrap();
    std::thread::sleep(std::time::Duration::from_millis(5));
    let b = s.create_node("", "host-b", "linux", "arm64", "v1").unwrap();
    // Empty name falls back to the hostname.
    assert_eq!(b.name, "host-b");
    // Newest first.
    let nodes = s.list_nodes();
    assert_eq!(nodes[0].id, b.id);
    assert_eq!(nodes[1].id, a.id);
    // Token lookup is exact.
    assert_eq!(s.node_by_token(&b.token).unwrap().id, b.id);
    assert!(s.node_by_token("").is_err());
    assert!(s.node_by_token("nope").is_err());
    // Touch updates heartbeat fields.
    s.touch_node(&a.id, "renamed", "linux2", "arm", "v2", "1.2.3.4").unwrap();
    let n = s.get_node(&a.id).unwrap();
    assert_eq!(n.hostname, "renamed");
    assert_eq!(n.os, "linux2");
    assert_eq!(n.ip, "1.2.3.4");
    assert!(n.last_seen > zero_time());
    // Deleting a node removes its jobs too.
    let job = opback_types::Job {
        id: String::new(), name: "j".into(), node_id: a.id.clone(),
        openlist_id: String::new(), source: "/s".into(), dest: "/d".into(),
        interval: 0, enabled: true, options: Default::default(),
        created_at: OffsetDateTime::now_utc(), updated_at: OffsetDateTime::now_utc(),
    };
    let job = s.create_job(job).unwrap();
    s.delete_node(&a.id).unwrap();
    assert!(s.get_job(&job.id).is_err());
    assert!(s.get_node(&a.id).is_err());
    assert!(s.delete_node(&a.id).is_err());
}

#[test]
fn openlists_crud_and_default_ensure() {
    let (s, _dir) = temp_store("openlists");
    let ol = s.create_openlist(opback_types::OpenList {
        id: String::new(), name: "ol1".into(), base_url: "http://ol1".into(),
        username: "u".into(), password: String::new(), status: String::new(),
        message: String::new(), last_check: zero_time(), created_at: zero_time(),
    })
    .unwrap();
    assert!(ol.id.starts_with("ol_"));
    assert_eq!(ol.status, "unknown");
    // Status updates.
    s.set_openlist_status(&ol.id, "ok", "").unwrap();
    assert_eq!(s.get_openlist(&ol.id).unwrap().status, "ok");
    // ensure_default creates 默认连接 and reuses it.
    s.ensure_default_openlist("http://dflt", "du", "dp").unwrap();
    s.ensure_default_openlist("http://dflt2", "du2", "dp2").unwrap();
    let ols = s.list_openlists();
    let dflt = ols.iter().find(|o| o.name == "默认连接").unwrap();
    assert_eq!(dflt.base_url, "http://dflt2");
    assert_eq!(dflt.username, "du2");
    assert_eq!(ols.len(), 2); // only one default despite two calls
    // Deleting clears job references.
    let job = s.create_job(opback_types::Job {
        id: String::new(), name: "j".into(), node_id: "n".into(),
        openlist_id: ol.id.clone(), source: "/s".into(), dest: "/d".into(),
        interval: 0, enabled: true, options: Default::default(),
        created_at: OffsetDateTime::now_utc(), updated_at: OffsetDateTime::now_utc(),
    })
    .unwrap();
    s.delete_openlist(&ol.id).unwrap();
    assert!(s.get_job(&job.id).unwrap().openlist_id.is_empty());
    assert_eq!(s.count_jobs_by_openlist(&ol.id), 0);
}

#[test]
fn legacy_settings_openlist_is_migrated() {
    let dir = std::env::temp_dir().join("opback-store-test-migrate");
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join("store.json");
    // A document as written by an older Go panel: single openlist in settings.
    fs::write(
        &path,
        r#"{
  "nodes": [],
  "jobs": [{"id":"job_old","name":"old","node_id":"n","source":"/s","dest":"/d",
            "interval":0,"enabled":true,"options":{},"created_at":"2026-01-01T00:00:00Z","updated_at":"2026-01-01T00:00:00Z"}],
  "runs": [],
  "settings": {"admin_user":"admin","admin_salt":"00","admin_pass_hash":"x",
    "session_secret":"sec","sync_interval":15,"max_runs":1000,
    "openlist":{"base_url":"http://legacy","username":"lu","password":"lp"}}
}"#,
    )
    .unwrap();
    let s = opback_store::open(&path).unwrap();
    let ols = s.list_openlists();
    assert_eq!(ols.len(), 1);
    assert_eq!(ols[0].name, "默认连接");
    assert_eq!(ols[0].base_url, "http://legacy");
    assert_eq!(ols[0].username, "lu");
    let jobs = s.list_jobs("");
    assert_eq!(jobs[0].openlist_id, ols[0].id);
    // Reopening is idempotent: no duplicate connections.
    let s2 = opback_store::open(&path).unwrap();
    assert_eq!(s2.list_openlists().len(), 1);
}

#[test]
fn runs_upsert_trim_and_ordering() {
    let (s, _dir) = temp_store("runs");
    let t0 = OffsetDateTime::now_utc();
    for i in 0..5 {
        let started = t0 - time::Duration::seconds(10 - i as i64);
        s.upsert_run(run(&format!("r{}", i), started)).unwrap();
    }
    // Update keeps existing logs when the new report carries none.
    let r1_started = t0 - time::Duration::seconds(9);
    let mut with_log = run("r1", r1_started);
    with_log.log = vec!["hello".into()];
    s.upsert_run(with_log.clone()).unwrap();
    let stored = s.get_run("r1").unwrap();
    assert_eq!(stored.log, vec!["hello".to_string()]);
    let mut no_log = run("r1", r1_started);
    no_log.log = vec![];
    s.upsert_run(no_log).unwrap();
    assert_eq!(s.get_run("r1").unwrap().log, vec!["hello".to_string()]);
    // Most recent first.
    let all = s.list_runs("", 0);
    assert_eq!(all[0].id, "r4");
    // Trim to max_runs.
    s.update_settings(|st| st.max_runs = 3).unwrap();
    s.upsert_run(run("r5", t0 + time::Duration::seconds(100))).unwrap();
    assert_eq!(s.list_runs("", 0).len(), 3);
    // Filtering by job and limit.
    assert_eq!(s.list_runs("job_x", 2).len(), 2);
    assert!(s.list_runs("other", 0).is_empty());
}

#[test]
fn notifications_prune_and_order() {
    let (s, _dir) = temp_store("notif");
    let t0 = OffsetDateTime::now_utc();
    for i in 0..600 {
        s.add_notification(Notification {
            id: format!("n{}", i),
            level: "info".into(),
            title: "t".into(),
            text: "x".into(),
            channel: "telegram".into(),
            ok: true,
            error: String::new(),
            created_at: t0 + time::Duration::seconds(i as i64),
        })
        .unwrap();
    }
    let all = s.list_notifications(0);
    assert_eq!(all.len(), 500);
    assert_eq!(all[0].id, "n599"); // newest first
    assert_eq!(s.list_notifications(10).len(), 10);
}

#[test]
fn jobs_defaults_and_update() {
    let (s, _dir) = temp_store("jobs");
    let j = s.create_job(opback_types::Job {
        id: String::new(), name: "web".into(), node_id: "n1".into(),
        openlist_id: String::new(), source: "/srv".into(), dest: "/b".into(),
        interval: 3600, enabled: true, options: Default::default(),
        created_at: zero_time(), updated_at: zero_time(),
    })
    .unwrap();
    assert!(j.id.starts_with("job_"));
    assert_eq!(j.options.concurrency, 2);
    let updated = s.update_job(&j.id, |job| job.name = "renamed".into()).unwrap();
    assert_eq!(updated.name, "renamed");
    assert!(updated.updated_at > updated.created_at || updated.updated_at >= j.created_at);
    assert_eq!(s.job_name(&j.id), "renamed");
    assert_eq!(s.job_name("missing"), "");
    s.delete_job(&j.id).unwrap();
    assert!(s.get_job(&j.id).is_err());
}

#[test]
fn go_written_store_json_loads() {
    let dir = std::env::temp_dir().join("opback-store-test-goload");
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join("store.json");
    // Includes fields the Go implementation always writes.
    fs::write(
        &path,
        r#"{
  "nodes": [{"id":"node_x","name":"a","token":"tok","hostname":"h","ip":"1.1.1.1",
             "os":"linux","arch":"amd64","agent_version":"v0.1.1",
             "last_seen":"2026-01-02T03:04:05Z","created_at":"2026-01-02T03:04:05Z"}],
  "jobs": [],
  "runs": [],
  "openlists": [],
  "notifications": [],
  "settings": {"admin_user":"admin","admin_salt":"73616c74","admin_pass_hash":"pbkdf2$210000$00",
               "session_secret":"s","enroll_token":"","sync_interval":15,"max_runs":1000,
               "openlist":{"base_url":"","username":"","password":""},
               "telegram":{"enabled":false,"bot_token":"","chat_id":"","notify_success":false,"notify_failure":false}}
}"#,
    )
    .unwrap();
    let s = opback_store::open(&path).unwrap();
    let nodes = s.list_nodes();
    assert_eq!(nodes.len(), 1);
    assert_eq!(nodes[0].id, "node_x");
    assert_eq!(nodes[0].token, "tok");
    assert!(s.node_by_token("tok").is_ok());
    // Settings survived untouched.
    assert_eq!(s.settings().admin_salt, "73616c74");
}

#[test]
fn agent_settings_round_trip() {
    let (s, _dir) = temp_store("agentcfg");
    s.update_settings(|st| {
        st.openlist = AgentConfig {
            base_url: "http://ol".into(),
            username: "u".into(),
            password: "p".into(),
        };
        st.telegram = TelegramSettings {
            enabled: true,
            bot_token: "123:ABC".into(),
            chat_id: "-100".into(),
            notify_success: true,
            notify_failure: true,
        };
        st.enroll_token = "enroll".into();
    })
    .unwrap();
    let set = s.settings();
    assert_eq!(set.openlist.base_url, "http://ol");
    assert!(set.telegram.enabled);
    assert_eq!(set.enroll_token, "enroll");
    let raw = fs::read_to_string(_dir.join("store.json")).unwrap();
    assert!(raw.contains("\"base_url\": \"http://ol\""));
    assert!(raw.contains("\"bot_token\": \"123:ABC\""));
    // TelegramSettings serializes enabled as false when unset.
    assert!(raw.contains("\"notify_success\": true"));
}

// TelegramSettings is re-exported through opback_types; keep the import honest.
#[allow(unused_imports)]
use opback_types as _types_marker;
