//! The public installer script and agent binary download.

use crate::http::{Ctx, Resp};
use crate::server::{Params, Server};
use std::sync::Arc;

/// Served at /install.sh. It downloads the platform-specific agent binary and
/// registers it as a systemd service, so the operator only has to paste a
/// single command on the target machine. Re-running it performs an in-place
/// upgrade while preserving identity and jobs.
const INSTALL_SCRIPT: &str = r##"#!/bin/sh
# opback Agent 一键安装脚本（Linux + systemd）
# 由面板自动生成，可通过 /install.sh 获取。
set -eu

PANEL_URL="__PANEL_URL__"
NODE_NAME=""
ENROLL_TOKEN=""
STATE_DIR="/var/lib/opback-agent"
DOWNLOAD_BASE=""
BIN_PATH="/usr/local/bin/opback-agent"
SERVICE_NAME="opback-agent"

usage() {
  cat <<'USAGE'
用法: install.sh [--panel-url URL] [选项]

说明:
  首次安装时用 --name 指定节点名称；在已安装的机器上再次运行本脚本
  （可不带任何参数）即为「就地覆盖升级」：更新 agent 二进制并重启服务，
  保留节点身份与已有备份任务。

选项:
  --panel-url URL       面板地址（默认取脚本来源地址），例如 http://10.0.0.1:8080
  --name NAME           本节点在面板中显示的名称（默认沿用已安装名称，否则用主机名）
  --enroll-token TOKEN  面板注册密钥（面板启用注册密钥时必填；更新时自动沿用）
  --state-dir DIR       状态目录（默认 /var/lib/opback-agent）
  --download-base URL   下载 agent 的来源地址（默认与 --panel-url 相同）
  -h, --help            显示帮助
USAGE
}

while [ $# -gt 0 ]; do
  case "$1" in
    --panel-url)     PANEL_URL="${2:-}"; shift 2 ;;
    --name)          NODE_NAME="${2:-}"; shift 2 ;;
    --enroll-token)  ENROLL_TOKEN="${2:-}"; shift 2 ;;
    --state-dir)     STATE_DIR="${2:-}"; shift 2 ;;
    --download-base) DOWNLOAD_BASE="${2:-}"; shift 2 ;;
    -h|--help)       usage; exit 0 ;;
    *) echo "未知参数: $1" >&2; usage >&2; exit 1 ;;
  esac
done

if [ -z "$PANEL_URL" ]; then
  echo "错误: 缺少 --panel-url" >&2
  usage >&2
  exit 1
fi
# 去掉结尾斜杠
PANEL_URL=$(printf '%s' "$PANEL_URL" | sed 's:/*$::')
[ -n "$DOWNLOAD_BASE" ] || DOWNLOAD_BASE="$PANEL_URL"
DOWNLOAD_BASE=$(printf '%s' "$DOWNLOAD_BASE" | sed 's:/*$::')

if [ "$(id -u)" -ne 0 ]; then
  echo "错误: 请以 root 运行（例如: ... | sudo bash -s -- ...）" >&2
  exit 1
fi

# 平滑更新：若本机已安装过该服务，且这次没有显式给出 --name / --enroll-token，
# 则沿用已有服务里的值。这样重复运行安装命令就是一次「就地覆盖升级」。
UNIT_PATH="/etc/systemd/system/$SERVICE_NAME.service"
if [ -f "$UNIT_PATH" ]; then
  if [ -z "$NODE_NAME" ]; then
    NODE_NAME=$(sed -n 's/.* -name "\([^"]*\)".*/\1/p' "$UNIT_PATH" | head -n 1)
  fi
  if [ -z "$ENROLL_TOKEN" ]; then
    ENROLL_TOKEN=$(sed -n 's/.* -enroll-token "\([^"]*\)".*/\1/p' "$UNIT_PATH" | head -n 1)
  fi
fi

if [ -z "$NODE_NAME" ]; then
  NODE_NAME=$(hostname 2>/dev/null || uname -n)
fi

OS=$(uname -s | tr '[:upper:]' '[:lower:]')
if [ "$OS" != "linux" ]; then
  echo "错误: 本脚本仅支持 Linux + systemd（当前系统: $OS）。其他平台请手动部署 agent。" >&2
  exit 1
fi

case "$(uname -m)" in
  x86_64|amd64)        ARCH=amd64 ;;
  aarch64|arm64)       ARCH=arm64 ;;
  armv7l|armv7|armhf)  ARCH=arm ;;
  *) echo "错误: 不支持的架构: $(uname -m)" >&2; exit 1 ;;
esac

if ! command -v systemctl >/dev/null 2>&1; then
  echo "错误: 未找到 systemctl，无法以服务方式安装。" >&2
  exit 1
fi

DL_URL="$DOWNLOAD_BASE/downloads/agent/$OS/$ARCH?v=$(date +%s)"
if [ -f "$BIN_PATH" ]; then
  echo "==> 检测到已有安装，执行覆盖更新（保留节点身份与备份任务）"
fi
echo "==> 下载 agent: $DL_URL"
TMP=$(mktemp)
trap 'rm -f "$TMP"' EXIT
if command -v curl >/dev/null 2>&1; then
  curl -fsSL -H 'Cache-Control: no-cache' -H 'Pragma: no-cache' "$DL_URL" -o "$TMP"
elif command -v wget >/dev/null 2>&1; then
  wget -qO "$TMP" "$DL_URL"
else
  echo "错误: 需要 curl 或 wget 才能下载 agent。" >&2
  exit 1
fi
chmod 0755 "$TMP"
AGENT_VERSION=$("$TMP" -version 2>/dev/null || printf '%s' 'unknown')
echo "==> 下载版本: $AGENT_VERSION"

# Write to a temp file in the same directory and rename it into place: this
# atomically replaces a running binary instead of failing with "Text file busy".
mkdir -p "$(dirname "$BIN_PATH")"
TMP_BIN="$(dirname "$BIN_PATH")/.opback-agent.new.$$"
install -m 0755 "$TMP" "$TMP_BIN"
mv -f "$TMP_BIN" "$BIN_PATH"
echo "==> 已安装二进制: $BIN_PATH"

mkdir -p "$STATE_DIR"

ENROLL_ARG=""
if [ -n "$ENROLL_TOKEN" ]; then
  ENROLL_ARG=" -enroll-token \"$ENROLL_TOKEN\""
fi

echo "==> 写入 systemd 服务: /etc/systemd/system/$SERVICE_NAME.service"
cat > "/etc/systemd/system/$SERVICE_NAME.service" <<EOF
[Unit]
Description=opback Agent
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
ExecStart=$BIN_PATH -panel-url "$PANEL_URL" -name "$NODE_NAME" -state-dir "$STATE_DIR" -service-name "$SERVICE_NAME"$ENROLL_ARG
Restart=always
RestartSec=10
# Let the detached uninstall helper survive when the panel removes this node.
KillMode=process

[Install]
WantedBy=multi-user.target
EOF

systemctl daemon-reload
# Always (re)start: "enable --now" alone leaves an already-running instance on
# its old ExecStart, so re-installing (new name / enroll token) would be a no-op.
systemctl enable "$SERVICE_NAME" >/dev/null 2>&1 || true
systemctl restart "$SERVICE_NAME"

echo "==> 安装完成，agent 已作为服务启动。"
echo "    状态: systemctl status $SERVICE_NAME"
echo "    日志: journalctl -u $SERVICE_NAME -f"
"##;

/// Serves the generic installer (public, so a fresh machine can bootstrap).
pub fn handle_install_script(srv: &Arc<Server>, ctx: &Ctx, _p: &Params) -> Resp {
    let body = INSTALL_SCRIPT.replace("__PANEL_URL__", &srv.agent_base_url(ctx));
    Resp::text(200, "text/x-shellscript; charset=utf-8", &body)
        .header("Cache-Control", "no-store")
}

/// Serves a prebuilt agent binary for the requested platform.
pub fn handle_agent_download(srv: &Arc<Server>, _ctx: &Ctx, p: &Params) -> Resp {
    let os_name = p.get("os").map(|s| s.to_lowercase()).unwrap_or_default();
    let arch = p.get("arch").map(|s| s.to_lowercase()).unwrap_or_default();
    if !platform_token(&os_name) || !platform_token(&arch) {
        return Resp::err(400, "非法的平台参数");
    }

    let mut name = format!("opback-agent-{}-{}", os_name, arch);
    if os_name == "windows" {
        name.push_str(".exe");
    }

    let dir = {
        let d = srv.agent_dir();
        if d.is_empty() { "bin".to_string() } else { d }
    };
    let path = std::path::Path::new(&dir).join(&name);
    let meta = match std::fs::metadata(&path) {
        Ok(m) if !m.is_dir() => m,
        _ => {
            return Resp::err(404, "未找到该平台的 agent 二进制，请先在面板机运行 make cross");
        }
    };
    let body = match std::fs::read(&path) {
        Ok(b) => b,
        Err(_) => return Resp::err(404, "agent 二进制不可用"),
    };
    Resp {
        status: 200,
        headers: vec![
            ("Content-Type".into(), "application/octet-stream".into()),
            (
                "Content-Disposition".into(),
                format!("attachment; filename=\"{}\"", name),
            ),
            ("Cache-Control".into(), "no-store".into()),
            ("Content-Length".into(), meta.len().to_string()),
        ],
        body,
    }
}

/// Reports whether `s` is a safe, simple OS/arch identifier.
fn platform_token(s: &str) -> bool {
    if s.is_empty() || s.len() > 16 {
        return false;
    }
    s.bytes().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn platform_tokens_are_strict() {
        assert!(platform_token("linux"));
        assert!(platform_token("amd64"));
        assert!(!platform_token(""));
        assert!(!platform_token("../etc"));
        assert!(!platform_token("Linux"));
        assert!(!platform_token(&"a".repeat(17)));
    }

    #[test]
    fn script_has_placeholder_and_no_backticks() {
        assert!(INSTALL_SCRIPT.contains("__PANEL_URL__"));
        assert!(!INSTALL_SCRIPT.contains('`'));
        assert!(INSTALL_SCRIPT.contains("systemctl restart"));
    }
}
