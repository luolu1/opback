//! Runs the central management panel: the web UI that manages nodes and backup
//! jobs, and the API the agents talk to.
//!
//! The front-end (web UI + admin API) and the back-end (agent API + installer)
//! listen on separate host/port pairs, configured through a JSON config file;
//! command-line flags override it and environment variables act as fallbacks,
//! in the precedence flag > config > env > default.

use opback_config::Config;
use opback_openlist::Cancel;
use opback_panel::server::Server;
use signal_hook::consts::{SIGINT, SIGTERM};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

fn env_or(key: &str, default: &str) -> String {
    match std::env::var(key) {
        Ok(v) if !v.is_empty() => v,
        _ => default.to_string(),
    }
}

fn first_non_empty(vals: &[&str]) -> String {
    for v in vals {
        if !v.trim().is_empty() {
            return v.to_string();
        }
    }
    String::new()
}

struct Args {
    config: Option<String>,
    web_addr: Option<String>,
    agent_addr: Option<String>,
    addr_alias: Option<String>,
    data: Option<String>,
    agent_dir: Option<String>,
    enroll_token: Option<String>,
    openlist_url: Option<String>,
    openlist_user: Option<String>,
    openlist_pass: Option<String>,
    reset_admin: bool,
    set_user: Option<String>,
    set_password: Option<String>,
    disable_2fa: bool,
    print_version: bool,
}

fn parse_args() -> Args {
    let mut a = Args {
        config: None,
        web_addr: None,
        agent_addr: None,
        addr_alias: None,
        data: None,
        agent_dir: None,
        enroll_token: None,
        openlist_url: None,
        openlist_user: None,
        openlist_pass: None,
        reset_admin: false,
        set_user: None,
        set_password: None,
        disable_2fa: false,
        print_version: false,
    };
    let argv: Vec<String> = std::env::args().skip(1).collect();
    let takes_value = |f: &str| {
        !matches!(f, "version" | "reset-admin" | "disable-2fa")
    };
    let mut i = 0;
    while i < argv.len() {
        let arg = &argv[i];
        let Some(flag) = arg.trim_start_matches('-').split('=').next().map(|s| s.to_string()) else {
            i += 1;
            continue;
        };
        let known = matches!(
            flag.as_str(),
            "config" | "web-addr" | "agent-addr" | "addr" | "data" | "agent-dir"
                | "enroll-token" | "openlist-url" | "openlist-user" | "openlist-pass"
                | "reset-admin" | "set-user" | "set-password" | "disable-2fa" | "version"
        );
        if !known {
            eprintln!("未知参数: {}", arg);
            i += 1;
            continue;
        }
        if let Some((f, v)) = arg.split_once('=') {
            let f = f.trim_start_matches('-').to_string();
            set_arg(&mut a, &f, Some(v.to_string()));
            i += 1;
            continue;
        }
        if takes_value(&flag) && i + 1 < argv.len() {
            set_arg(&mut a, &flag, Some(argv[i + 1].clone()));
            i += 2;
        } else {
            set_arg(&mut a, &flag, None);
            i += 1;
        }
    }
    a
}

fn set_arg(a: &mut Args, flag: &str, val: Option<String>) {
    match flag {
        "config" => a.config = Some(val.unwrap_or_default()),
        "web-addr" => a.web_addr = val,
        "agent-addr" => a.agent_addr = val,
        "addr" => a.addr_alias = val,
        "data" => a.data = val,
        "agent-dir" => a.agent_dir = val,
        "enroll-token" => a.enroll_token = val,
        "openlist-url" => a.openlist_url = val,
        "openlist-user" => a.openlist_user = val,
        "openlist-pass" => a.openlist_pass = val,
        "set-user" => a.set_user = Some(val.unwrap_or_default()),
        "set-password" => a.set_password = Some(val.unwrap_or_default()),
        "reset-admin" => a.reset_admin = val.map(|v| v != "false").unwrap_or(true),
        "disable-2fa" => a.disable_2fa = val.map(|v| v != "false").unwrap_or(true),
        "version" => a.print_version = val.map(|v| v != "false").unwrap_or(true),
        _ => {}
    }
}

fn log_line(msg: &str) {
    let stamp = time::OffsetDateTime::now_utc()
        .format(time::macros::format_description!(
            "[year]/[month]/[day] [hour]:[minute]:[second]"
        ))
        .unwrap_or_default();
    eprintln!("{} {}", stamp, msg);
}

fn main() {
    let args = parse_args();
    if args.print_version {
        println!("{}", opback_panel::version());
        return;
    }

    let cfg = match opback_config::load(
        &args.config.clone().unwrap_or_else(|| env_or("OPBACK_CONFIG", "./config.json")),
        Config::default(),
    ) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{}", e);
            std::process::exit(1);
        }
    };

    // Resolve the data directory before opening the store, so the offline
    // reset flags can find it.
    let data_dir = first_non_empty(&[
        args.data.as_deref().unwrap_or(""),
        &cfg.data_dir,
        &env_or("OPBACK_DATA", ""),
        "./panel-data",
    ]);
    if let Err(e) = std::fs::create_dir_all(&data_dir) {
        log_line(&format!("创建数据目录失败: {}", e));
        std::process::exit(1);
    }
    let st = match opback_store::open(&Path::new(&data_dir).join("store.json")) {
        Ok(s) => Arc::new(s),
        Err(e) => {
            log_line(&format!("打开数据存储失败: {}", e));
            std::process::exit(1);
        }
    };

    if args.reset_admin || args.set_user.is_some() || args.set_password.is_some() || args.disable_2fa {
        if let Err(e) = run_admin_reset(
            &st,
            args.reset_admin,
            args.set_user.as_deref().unwrap_or(""),
            args.set_password.as_deref().unwrap_or(""),
            args.disable_2fa,
        ) {
            log_line(&format!("重置失败: {}", e));
            std::process::exit(1);
        }
        return;
    }

    // Web listener: flag > config > env > default.
    let mut resolved_web = first_non_empty(&[
        args.web_addr.as_deref().unwrap_or(""),
        &cfg.web.addr().unwrap_or_default(),
        &env_or("OPBACK_WEB_ADDR", ""),
    ]);
    if resolved_web.is_empty() {
        resolved_web = first_non_empty(&[
            args.addr_alias.as_deref().unwrap_or(""),
            &env_or("OPBACK_ADDR", ""),
            ":8080",
        ]);
    }
    let resolved_agent = first_non_empty(&[
        args.agent_addr.as_deref().unwrap_or(""),
        &cfg.agent.addr().unwrap_or_default(),
        &env_or("OPBACK_AGENT_ADDR", ""),
        ":8081",
    ]);
    let a_dir = first_non_empty(&[
        args.agent_dir.as_deref().unwrap_or(""),
        &cfg.agent_dir,
        &env_or("OPBACK_AGENT_DIR", ""),
        "./bin",
    ]);

    // Apply bootstrap values only when they carry a value.
    let _ = st.update_settings(|s| {
        let v = first_non_empty(&[
            args.enroll_token.as_deref().unwrap_or(""),
            &cfg.enroll_token,
            &env_or("OPBACK_ENROLL_TOKEN", ""),
        ]);
        if !v.is_empty() {
            s.enroll_token = v;
        }
    });
    let ol_url = first_non_empty(&[
        args.openlist_url.as_deref().unwrap_or(""),
        &cfg.openlist.url,
        &env_or("OPBACK_OPENLIST_URL", ""),
    ]);
    if !ol_url.is_empty() {
        let user = first_non_empty(&[
            args.openlist_user.as_deref().unwrap_or(""),
            &cfg.openlist.username,
            &env_or("OPBACK_OPENLIST_USER", ""),
        ]);
        let pass = first_non_empty(&[
            args.openlist_pass.as_deref().unwrap_or(""),
            &cfg.openlist.password,
            &env_or("OPBACK_OPENLIST_PASS", ""),
        ]);
        if let Err(e) = st.ensure_default_openlist(&ol_url, &user, &pass) {
            log_line(&format!("写入 OpenList 连接失败: {}", e));
        }
    }

    let srv = Server::new(st.clone());
    srv.set_agent_dir(&a_dir);
    srv.set_agent_addr(&resolved_agent);
    srv.set_agent_public_url(&cfg.agent_public_url);
    srv.set_trusted_origins(&cfg.trusted_origins);
    srv.set_version(opback_panel::version());
    // Serve the session cookie over TLS only when we actually terminate TLS.
    let cookie_secure = cfg.cookie_secure || (!cfg.tls_cert.is_empty() && !cfg.tls_key.is_empty());
    srv.set_cookie_secure(cookie_secure);

    // The Telegram bot idles until an operator enables it in Settings.
    let bot_stop = Cancel::new();
    {
        let srv = Arc::clone(&srv);
        let stop = bot_stop.clone();
        std::thread::spawn(move || srv.run_bot(&stop));
    }

    let settings = st.settings();
    if st.list_openlists().is_empty() {
        log_line("提示：尚未配置 OpenList 连接，请登录面板后在“OpenList 连接”中添加。");
    }
    if settings.enroll_token.is_empty() {
        log_line("警告：未设置 Agent 注册密钥，任何能访问后端端口的客户端都可注册节点。建议在“设置”中配置注册密钥。");
    }

    log_line("OpenList 备份面板已启动");
    log_line(&format!("  前端 (Web UI + 管理 API): {}", resolved_web));
    log_line(&format!("  后端 (Agent 接入 + 安装脚本): {}", resolved_agent));
    if st.check_admin(&settings.admin_user, "admin") {
        log_line(&format!("首次登录默认账号：{} / admin（请尽快修改密码）", settings.admin_user));
    } else {
        log_line(&format!("当前管理员：{}", settings.admin_user));
    }

    // Request counter so shutdown can wait for in-flight handlers.
    let active: Arc<AtomicUsize> = Arc::new(AtomicUsize::new(0));
    let (web_ok, agent_ok) = (
        spawn_listener(&resolved_web, Arc::clone(&srv), true, Arc::clone(&active), &cfg),
        spawn_listener(&resolved_agent, Arc::clone(&srv), false, Arc::clone(&active), &cfg),
    );

    let sig = Arc::new(AtomicBool::new(false));
    if signal_hook::flag::register(SIGINT, Arc::clone(&sig)).is_err()
        || signal_hook::flag::register(SIGTERM, Arc::clone(&sig)).is_err()
    {
        log_line("注册信号处理器失败");
        std::process::exit(1);
    }
    loop {
        std::thread::sleep(Duration::from_millis(100));
        if sig.load(Ordering::SeqCst) {
            log_line("正在关闭…");
            bot_stop.cancel();
            // Let in-flight requests finish (up to 10s, like the Go panel).
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            while active.load(Ordering::SeqCst) > 0 && std::time::Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(100));
            }
            let _ = (web_ok, agent_ok);
            return;
        }
    }
}

/// Serves every incoming request on its own thread.
/// Go's net.Listen accepts ":8080" (all interfaces); tiny_http needs an
/// explicit host, so expand a bare ":port" form.
pub fn normalize_bind_addr(addr: &str) -> String {
    match addr.strip_prefix(':') {
        Some(port) if !port.is_empty() && port.chars().all(|c| c.is_ascii_digit()) => {
            format!("0.0.0.0:{}", port)
        }
        _ => addr.to_string(),
    }
}

fn spawn_listener(
    addr: &str,
    srv: Arc<Server>,
    web: bool,
    active: Arc<AtomicUsize>,
    cfg: &Config,
) -> bool {
    let addr = normalize_bind_addr(addr);
    let use_tls = web && !cfg.tls_cert.is_empty() && !cfg.tls_key.is_empty();
    let server: Result<tiny_http::Server, String> = if use_tls {
        match (
            std::fs::read(&cfg.tls_cert).or_else(|_| std::fs::read(&cfg.tls_cert)),
            std::fs::read(&cfg.tls_key),
        ) {
            (Ok(cert), Ok(key)) => {
                let ssl = tiny_http::SslConfig { certificate: cert, private_key: key };
                tiny_http::Server::https(&addr, ssl).map_err(|e| e.to_string())
            }
            _ => Err(format!("无法读取 TLS 证书 {} / 密钥 {}", cfg.tls_cert, cfg.tls_key)),
        }
    } else {
        tiny_http::Server::http(&addr).map_err(|e| e.to_string())
    };
    let server = match server {
        Ok(s) => s,
        Err(e) => {
            log_line(&format!("服务退出: {}", e));
            std::process::exit(1);
        }
    };
    std::thread::spawn(move || loop {
        match server.recv() {
            Ok(mut req) => {
                active.fetch_add(1, Ordering::SeqCst);
                let srv = Arc::clone(&srv);
                let active = Arc::clone(&active);
                std::thread::spawn(move || {
                    // Read the request (method/URL/headers/body) up front so the
                    // original request can still be responded to afterwards.
                    let ctx = opback_panel::http::Ctx::from_tiny(&mut req);
                    let resp = if web { srv.handle_web(ctx) } else { srv.handle_agent(ctx) };
                    resp.apply(req);
                    active.fetch_sub(1, Ordering::SeqCst);
                });
            }
            Err(_) => break,
        }
    });
    true
}

#[cfg(test)]
mod tests {
    use super::normalize_bind_addr;

    #[test]
    fn expands_bare_port_bindings() {
        assert_eq!(normalize_bind_addr(":8080"), "0.0.0.0:8080");
        assert_eq!(normalize_bind_addr(":1"), "0.0.0.0:1");
        assert_eq!(normalize_bind_addr("127.0.0.1:8080"), "127.0.0.1:8080");
        assert_eq!(normalize_bind_addr("0.0.0.0:8081"), "0.0.0.0:8081");
        assert_eq!(normalize_bind_addr("localhost:9000"), "localhost:9000");
    }
}

/// Performs offline credential recovery and prints the outcome.
fn run_admin_reset(
    st: &opback_store::Store,
    full: bool,
    user: &str,
    password: &str,
    disable_2fa: bool,
) -> Result<(), String> {
    let set = st.settings();
    let mut new_user = set.admin_user.clone();
    let mut new_pass = String::new();
    if full {
        new_user = "admin".to_string();
        new_pass = opback_store::random_hex(12);
    }
    let u = user.trim();
    if !u.is_empty() {
        new_user = u.to_string();
    }
    if !password.is_empty() {
        new_pass = password.to_string();
    }
    if !new_pass.is_empty() {
        if new_pass.chars().count() < 8 {
            return Err("密码至少 8 位".to_string());
        }
        st.set_admin_password(&new_user, &new_pass).map_err(|e| e.to_string())?;
        println!("已设置管理员：{}\n新密码：{}", new_user, new_pass);
    } else if new_user != set.admin_user {
        st.set_admin_user(&new_user).map_err(|e| e.to_string())?;
        println!("已重命名管理员：{}", new_user);
    }
    if disable_2fa || full {
        st.disable_two_fa().map_err(|e| e.to_string())?;
        println!("已关闭两步验证（2FA）");
    }
    println!("完成。请重新启动面板。");
    Ok(())
}
