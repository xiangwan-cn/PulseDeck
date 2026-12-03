//! Optional desktop Secret Service storage. No secret is put in argv or logs.
//! Codex's live auth.json remains in its owner-selected file format.
use super::storage::{read_json, write_json};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    io::{Read, Write},
    os::unix::process::CommandExt,
    path::Path,
    process::{Command, Stdio},
    sync::{LazyLock, Mutex},
    time::{Duration, Instant},
};
// Item ids are immutable: writes publish a new id. Keep a bounded process-local
// cache so rendering an already-open account dialog does not spawn helpers.
static CACHE: LazyLock<Mutex<HashMap<String, Value>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
fn remember(id: &str, value: &Value) {
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if cache.len() >= 32 {
        cache.clear();
    }
    cache.insert(id.into(), value.clone());
}

fn call(operation: &str, id: &str, input: Option<Vec<u8>>) -> Result<Vec<u8>, String> {
    if id.is_empty()
        || id.len() > 100
        || !id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
    {
        return Err("密钥环引用无效".into());
    }
    let mut command = Command::new("secret-tool");
    command.arg(operation);
    if operation == "store" {
        command.args(["--label", "PulseDeck Codex"]);
    }
    let mut child = command
        .args(["application", "pulsedeck-codex", "profile", id])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .map_err(|_| "密钥环需要安装 libsecret 的 secret-tool")?;
    let mut stdin = child.stdin.take().ok_or("密钥环输入不可用")?;
    let stdout = child.stdout.take().ok_or("密钥环输出不可用")?;
    let writer = std::thread::spawn(move || {
        if let Some(bytes) = input {
            stdin.write_all(&bytes)?;
        }
        Ok::<_, std::io::Error>(())
    });
    let reader = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        stdout
            .take(2 * 1024 * 1024 + 1)
            .read_to_end(&mut bytes)
            .map(|_| bytes)
    });
    let deadline = Instant::now() + Duration::from_secs(15);
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Ok(status),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
            _ => {
                unsafe {
                    libc::kill(-(child.id() as libc::pid_t), libc::SIGKILL);
                }
                let _ = child.kill();
                let _ = child.wait();
                break Err("密钥环未响应，请解锁系统密钥环后重试");
            }
        }
    };
    let written = writer.join().map_err(|_| "密钥环写入失败")?;
    let bytes = reader
        .join()
        .map_err(|_| "密钥环读取失败")?
        .map_err(|_| "密钥环读取失败")?;
    if !status?.success() || written.is_err() || bytes.len() > 2 * 1024 * 1024 {
        return Err("密钥环操作失败，请检查系统密钥环是否已解锁".into());
    }
    Ok(bytes)
}
pub fn read(path: &Path) -> Result<Value, String> {
    let value = read_json(path)?;
    if let Some(id) = value["pulsedeck_secret"].as_str() {
        if let Some(value) = CACHE
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(id)
            .cloned()
        {
            return Ok(value);
        }
        let value =
            serde_json::from_slice(&call("lookup", id, None)?).map_err(|_| "密钥环凭据无效")?;
        remember(id, &value);
        Ok(value)
    } else {
        Ok(value)
    }
}
pub fn write(path: &Path, value: &Value, keyring: bool) -> Result<(), String> {
    let previous = read_json(path).ok();
    let previous_id = previous
        .as_ref()
        .and_then(|v| v["pulsedeck_secret"].as_str());
    if !keyring && previous_id.is_none() {
        return write_json(path, value);
    }
    // Use a new item per write so a failed publication retains the old secret.
    let id = format!(
        "pd-{}-{}",
        std::process::id(),
        crate::core::time::unix_duration().as_nanos()
    );
    let bytes = serde_json::to_vec(value).map_err(|_| "凭据无法编码")?;
    call("store", &id, Some(bytes))?;
    let verified: Value =
        serde_json::from_slice(&call("lookup", &id, None)?).map_err(|_| "密钥环校验失败")?;
    if &verified != value {
        return Err("密钥环写后校验失败".into());
    }
    if let Err(error) = write_json(path, &json!({"pulsedeck_secret":id})) {
        let _ = call("clear", &id, None);
        return Err(error);
    }
    if let Some(old) = previous_id {
        let _ = call("clear", old, None);
        CACHE.lock().unwrap_or_else(|e| e.into_inner()).remove(old);
    }
    remember(&id, value);
    Ok(())
}
pub fn delete(path: &Path) -> Result<(), String> {
    if let Some(id) = read_json(path)?["pulsedeck_secret"].as_str() {
        call("clear", id, None)?;
        CACHE.lock().unwrap_or_else(|e| e.into_inner()).remove(id);
    }
    std::fs::remove_file(path).map_err(|_| "无法删除本地凭据".into())
}
