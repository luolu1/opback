//! Self-uninstall: notify the panel, then run a detached cleanup script.

use std::path::Path;
use std::process::{Command, Stdio};

/// The unit installed by the panel's install script.
pub const DEFAULT_SERVICE_NAME: &str = "opback-agent";

/// Returns a POSIX shell script that removes the systemd unit, the binary and
/// the state directory, or `None` when the platform is unsupported.
pub fn cleanup_script(service_name: &str, state_dir: &str, binary: Option<&Path>) -> Option<String> {
    if !cfg!(target_os = "linux") {
        return None;
    }
    let svc = shell_quote(service_name);
    let unit = shell_quote(&format!("/etc/systemd/system/{}.service", service_name));
    let bin = shell_quote(&binary.map(|b| b.to_string_lossy().to_string()).unwrap_or_default());
    let state = shell_quote(state_dir);

    // sleep 1 gives the current process time to exit before the binary is
    // removed. Disabling the unit first prevents a restart.
    Some(format!(
        r#"#!/bin/sh
set -u
sleep 1
if command -v systemctl >/dev/null 2>&1; then
  systemctl disable --now {svc} >/dev/null 2>&1 || true
fi
rm -f {unit}
if command -v systemctl >/dev/null 2>&1; then
  systemctl daemon-reload >/dev/null 2>&1 || true
fi
if [ -n {bin} ]; then rm -f {bin}; fi
if [ -n {state} ]; then rm -rf {state}; fi
exit 0
"#
    ))
}

/// Wraps `s` in single quotes for safe interpolation into `sh`.
fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// Runs the cleanup script in a new process group so it survives this
/// process exiting (and systemd stopping the unit with KillMode=process).
pub fn detach_cleanup(script: &str) -> std::io::Result<()> {
    let mut cmd = Command::new("sh");
    cmd.arg("-c")
        .arg(script)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // A fresh process group is not signalled when only the main PID is killed.
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    let child = cmd.spawn()?;
    // Drop without waiting: the child keeps running after we exit.
    drop(child);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_quote_escapes_single_quotes() {
        assert_eq!(shell_quote("abc"), "'abc'");
        assert_eq!(shell_quote("a'b"), r"'a'\''b'");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn script_contains_paths_and_quotes() {
        let script = cleanup_script("opback-agent", "/var/lib/opback", Some(Path::new("/usr/bin/opback-agent"))).unwrap();
        assert!(script.contains("systemctl disable --now 'opback-agent'"));
        assert!(script.contains("rm -f '/etc/systemd/system/opback-agent.service'"));
        assert!(script.contains("/usr/bin/opback-agent"));
        assert!(script.contains("rm -rf '/var/lib/opback'"));
    }
}
