//! Runs on each machine that should be backed up: registers with the panel,
//! pulls its backup jobs, and uploads files to OpenList on schedule (or once,
//! with -once).

use opback_agent::{version, Agent, Config, RunError};
use opback_openlist::Cancel;
use signal_hook::consts::{SIGINT, SIGTERM};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

fn env_or(key: &str, default: &str) -> String {
    match std::env::var(key) {
        Ok(v) if !v.is_empty() => v,
        _ => default.to_string(),
    }
}

/// Parses Go-style flags: `-flag value`, `-flag=value`, `--flag` for booleans.
struct Args {
    version: bool,
    panel_url: String,
    name: String,
    enroll_token: String,
    state_dir: String,
    service_name: String,
    once: bool,
}

fn parse_args() -> Args {
    let mut a = Args {
        version: false,
        panel_url: String::new(),
        name: String::new(),
        enroll_token: String::new(),
        state_dir: String::new(),
        service_name: String::new(),
        once: false,
    };
    let argv: Vec<String> = std::env::args().skip(1).collect();
    let mut i = 0;
    let known = |name: &str| {
        matches!(
            name,
            "version" | "panel-url" | "name" | "enroll-token" | "state-dir" | "service-name" | "once"
        )
    };
    while i < argv.len() {
        let arg = &argv[i];
        let Some(flag) = arg.strip_prefix('-') else {
            eprintln!("忽略未知参数：{}", arg);
            i += 1;
            continue;
        };
        let flag = flag.trim_start_matches('-').to_string();
        if !known(&flag) {
            eprintln!("忽略未知参数：{}", arg);
            i += 1;
            continue;
        }
        let bool_flag = matches!(flag.as_str(), "version" | "once");
        // Inline value: -flag=value
        if let Some((_, val)) = flag.split_once('=') {
            let val = val.to_string();
            set_arg(&mut a, flag.split('=').next().unwrap_or(""), Some(val));
            i += 1;
            continue;
        }
        let mut inline: Option<(String, String)> = None;
        if arg.contains('=') {
            if let Some(pos) = arg.find('=') {
                inline = Some((arg[..pos].trim_start_matches('-').to_string(), arg[pos + 1..].to_string()));
            }
        }
        if let Some((f, v)) = inline {
            set_arg(&mut a, &f, Some(v));
            i += 1;
            continue;
        }
        if bool_flag {
            set_arg(&mut a, &flag, None);
            i += 1;
        } else if i + 1 < argv.len() {
            set_arg(&mut a, &flag, Some(argv[i + 1].clone()));
            i += 2;
        } else {
            eprintln!("参数 -{} 需要一个值", flag);
            i += 1;
        }
    }
    a
}

fn set_arg(a: &mut Args, flag: &str, val: Option<String>) {
    match flag {
        "version" => a.version = val.map(|v| v != "false").unwrap_or(true),
        "once" => a.once = val.map(|v| v != "false").unwrap_or(true),
        "panel-url" => a.panel_url = val.unwrap_or_default(),
        "name" => a.name = val.unwrap_or_default(),
        "enroll-token" => a.enroll_token = val.unwrap_or_default(),
        "state-dir" => a.state_dir = val.unwrap_or_default(),
        "service-name" => a.service_name = val.unwrap_or_default(),
        _ => {}
    }
}

fn main() {
    let args = parse_args();
    if args.version {
        println!("{}", version());
        return;
    }

    let cfg = Config {
        panel_url: if args.panel_url.is_empty() {
            env_or("OPBACK_PANEL_URL", "")
        } else {
            args.panel_url
        },
        name: if args.name.is_empty() { env_or("OPBACK_NAME", "") } else { args.name },
        enroll_token: if args.enroll_token.is_empty() {
            env_or("OPBACK_ENROLL_TOKEN", "")
        } else {
            args.enroll_token
        },
        state_dir: if args.state_dir.is_empty() {
            env_or("OPBACK_STATE_DIR", "./agent-state")
        } else {
            args.state_dir
        },
        service_name: if args.service_name.is_empty() {
            env_or("OPBACK_SERVICE_NAME", "opback-agent")
        } else {
            args.service_name
        },
        once: args.once,
    };

    let agent = match Agent::new(cfg) {
        Ok(a) => a,
        Err(e) => {
            opback_agent::log_line(&format!("初始化失败: {}", e));
            std::process::exit(1);
        }
    };

    let flag = Arc::new(AtomicBool::new(false));
    if signal_hook::flag::register(SIGINT, Arc::clone(&flag)).is_err()
        || signal_hook::flag::register(SIGTERM, Arc::clone(&flag)).is_err()
    {
        opback_agent::log_line("注册信号处理器失败");
        std::process::exit(1);
    }
    let global = Cancel::from_atomic(flag);

    match agent.run(&global) {
        Err(RunError::Uninstalled) => {
            opback_agent::log_line("agent 已按面板指令卸载，进程退出");
        }
        Err(RunError::Cancelled) => {
            opback_agent::log_line("agent 已停止");
        }
        Err(RunError::Other(e)) => {
            opback_agent::log_line(&format!("agent 退出: {}", e));
            std::process::exit(1);
        }
        Ok(()) => {
            opback_agent::log_line("agent 已停止");
        }
    }
}
