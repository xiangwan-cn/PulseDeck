//! Scoped lifecycle operations through the official `codex app-server daemon`
//! commands only; never signal processes directly.
//!
//! Upstream behaviour this relies on (openai/codex `app-server-daemon`):
//! - `version` exits non-zero when the control socket is not reachable, so a
//!   stopped backend is detected by probing the socket, not by the exit code.
//! - `stop`/`restart` drain running work for `shutdownGraceSeconds` (default
//!   60, at most 300) from `app-server-daemon/settings.json`, and may first
//!   wait for another lifecycle operation's lock.
//! - `restart` relaunches the managed backend and waits until it is ready, so
//!   the new process reads the current `CODEX_HOME/auth.json`.
use super::config::Config;
use serde_json::Value;
use std::{
    os::unix::fs::{FileTypeExt, MetadataExt},
    path::Path,
    process::Stdio,
    time::Duration,
};

const DEFAULT_GRACE_SECONDS: u64 = 60;
const MAX_GRACE_SECONDS: u64 = 300;
/// Covers an upstream lock wait, relaunch and readiness on top of the grace.
const LIFECYCLE_SLACK_SECONDS: u64 = 120;

enum Status {
    Running(Value),
    NotRunning,
}

fn socket_path(config: &Config) -> std::path::PathBuf {
    config
        .codex_home
        .join("app-server-control/app-server-control.sock")
}

fn grace_seconds(config: &Config) -> u64 {
    std::fs::read(config.codex_home.join("app-server-daemon/settings.json"))
        .ok()
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
        .and_then(|v| v["shutdownGraceSeconds"].as_u64())
        .unwrap_or(DEFAULT_GRACE_SECONDS)
        .min(MAX_GRACE_SECONDS)
}

fn lifecycle_command(config: &Config, action: &'static str) -> tokio::process::Command {
    let mut command = tokio::process::Command::new(&config.codex_binary);
    command
        .args(["app-server", "daemon", action])
        .env("CODEX_HOME", &config.codex_home)
        .stdin(Stdio::null())
        .stderr(Stdio::null());
    command
}

async fn status(config: &Config) -> Result<Status, String> {
    let mut command = lifecycle_command(config, "version");
    command.stdout(Stdio::piped()).kill_on_drop(true);
    let output = tokio::time::timeout(Duration::from_secs(30), command.output())
        .await
        .map_err(|_| "读取 Codex 后端状态超时，请在终端检查".to_string())?
        .map_err(|_| "无法执行 Codex CLI，请检查 codex_binary".to_string())?;
    if output.status.success() {
        let value: Value = serde_json::from_slice(&output.stdout)
            .map_err(|_| "无法识别 Codex 后端状态".to_string())?;
        return Ok(if value["status"].as_str() == Some("running") {
            Status::Running(value)
        } else {
            Status::NotRunning
        });
    }
    // `version` fails whenever nothing answers on the control socket. Only
    // treat that as "not running" when the socket indeed refuses connections.
    if std::os::unix::net::UnixStream::connect(socket_path(config)).is_err() {
        Ok(Status::NotRunning)
    } else {
        Err("Codex 后端状态命令失败，请确认 CLI 支持 app-server daemon".into())
    }
}

async fn run(config: &Config, action: &'static str) -> Result<(), String> {
    let mut command = lifecycle_command(config, action);
    // Need only the exit status. Do not await EOF on a pipe that a newly
    // spawned long-lived backend could inherit. Do not kill the client on
    // timeout either: interrupting it midway could leave the backend stopped.
    command.stdout(Stdio::null()).kill_on_drop(false);
    let limit = Duration::from_secs(grace_seconds(config) + LIFECYCLE_SLACK_SECONDS);
    let status = tokio::time::timeout(limit, command.status())
        .await
        .map_err(|_| {
            format!(
                "等待 Codex 后端{}超过 {} 秒，操作仍在后台进行，请稍后刷新或在终端检查",
                if action == "restart" { "重启" } else { "停止" },
                limit.as_secs()
            )
        })?
        .map_err(|_| "无法执行 Codex CLI，请检查 codex_binary".to_string())?;
    if status.success() {
        Ok(())
    } else {
        Err(format!(
            "Codex 后端{}命令失败，请在终端运行 codex app-server daemon {action} 查看原因",
            if action == "restart" { "重启" } else { "停止" }
        ))
    }
}

fn verified_pid(home: &Path, version: &Value) -> Result<u32, String> {
    let check = || -> Option<u32> {
        if version["status"].as_str()? != "running" || version["backend"].as_str()? != "pid" {
            return None;
        }
        let home = home.canonicalize().ok()?;
        let socket = home.join("app-server-control/app-server-control.sock");
        let reported = Path::new(version["socketPath"].as_str()?)
            .canonicalize()
            .ok()?;
        if reported != socket.canonicalize().ok()? {
            return None;
        }
        let metadata = reported.metadata().ok()?;
        let owner = home.metadata().ok()?.uid();
        if !metadata.file_type().is_socket() || metadata.uid() != owner {
            return None;
        }
        for name in ["daemon.pid", "app-server.pid"] {
            let Some(pid) = std::fs::read(home.join("app-server-daemon").join(name))
                .ok()
                .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
                .and_then(|v| v["pid"].as_u64())
                .and_then(|p| u32::try_from(p).ok())
                .filter(|p| *p > 0)
            else {
                continue;
            };
            let proc = std::path::PathBuf::from(format!("/proc/{pid}"));
            if proc.metadata().ok()?.uid() != owner {
                continue;
            }
            let args = std::fs::read(proc.join("cmdline")).ok()?;
            let args: Vec<&[u8]> = args.split(|b| *b == 0).filter(|a| !a.is_empty()).collect();
            let executable = args.first().and_then(|a| std::str::from_utf8(a).ok())?;
            if Path::new(executable).file_name()?.to_str()? == "codex"
                && args.get(1).copied() == Some(b"app-server")
                && args
                    .windows(2)
                    .any(|a| a == [b"--listen".as_slice(), b"unix://".as_slice()])
            {
                return Some(pid);
            }
        }
        None
    };
    check().ok_or_else(|| {
        "无法核对该配置的 Codex 后端进程或控制 socket，未执行停止；请手动检查".into()
    })
}

pub async fn stop(config: &Config) -> Result<String, String> {
    let Status::Running(before) = status(config).await? else {
        return Ok("Codex 常驻后端未运行；需要时请手动打开 CLI。".into());
    };
    verified_pid(&config.codex_home, &before)?;
    run(config, "stop").await?;
    if let Status::Running(_) = status(config).await? {
        return Err("Codex 后端仍在运行，未确认停止；请手动检查。".into());
    }
    Ok("Codex 常驻后端已停止；请手动打开 CLI，以读取已保存的登录凭据。".into())
}

/// Restart a running managed backend so it loads the saved CLI credentials.
/// A backend that is not running is left alone; the next CLI launch reads the
/// new credentials anyway.
pub async fn restart(config: &Config) -> Result<String, String> {
    let Status::Running(before) = status(config).await? else {
        return Ok("Codex 常驻后端未运行，无需重启；下次打开 CLI 会使用已保存的登录凭据。".into());
    };
    let old_pid = verified_pid(&config.codex_home, &before)?;
    run(config, "restart").await?;
    let Status::Running(after) = status(config).await? else {
        return Err("Codex 后端重启后未就绪，请在终端运行 codex app-server daemon start".into());
    };
    let new_pid = verified_pid(&config.codex_home, &after)
        .map_err(|_| "Codex 后端已重启，但无法核对新进程，请手动检查".to_string())?;
    if new_pid == old_pid {
        return Err("Codex 后端进程未变化，未确认重启；请手动检查".into());
    }
    Ok("Codex 常驻后端已重启并使用已保存的登录凭据；已打开的 CLI 窗口需重新连接。".into())
}
