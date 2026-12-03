//! Explicit earned-reset actions through the official app-server protocol.
//! The isolated process receives an access token only, never a refresh token.
use super::{
    config::Config,
    model::{now, ResetCredit},
    storage::{self, Credentials},
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{io::Read, path::PathBuf, process::Stdio, time::Duration};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[derive(Clone, Serialize, Deserialize)]
pub struct Attempt {
    pub owner: String,
    pub credit: ResetCredit,
    pub idempotency_key: String,
    pub created_at: i64,
    pub retry_at: i64,
    pub outcome: Option<String>,
    #[serde(default)]
    pub completed_at: i64,
}
impl Attempt {
    pub fn new(owner: String, credit: ResetCredit) -> Result<Self, String> {
        let mut bytes = [0u8; 16];
        std::fs::File::open("/dev/urandom")
            .and_then(|mut f| f.read_exact(&mut bytes))
            .map_err(|_| "无法生成重置操作标识")?;
        bytes[6] = (bytes[6] & 15) | 64;
        bytes[8] = (bytes[8] & 63) | 128;
        let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
        Ok(Self {
            owner,
            credit,
            idempotency_key: format!(
                "{}-{}-{}-{}-{}",
                &hex[..8],
                &hex[8..12],
                &hex[12..16],
                &hex[16..20],
                &hex[20..]
            ),
            created_at: now(),
            retry_at: 0,
            outcome: None,
            completed_at: 0,
        })
    }
}
fn file(config: &Config, id: &str) -> Result<PathBuf, String> {
    if id.is_empty()
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err("账号标识无效".into());
    }
    Ok(config.cache_file.with_file_name(format!("reset-{id}.json")))
}
pub fn load(config: &Config, id: &str) -> Result<Option<Attempt>, String> {
    let path = file(config, id)?;
    if !path.exists() {
        return Ok(None);
    }
    let value = storage::read_json(&path)?;
    let attempt: Attempt =
        serde_json::from_value(value).map_err(|_| "重置操作记录损坏，已停止使用重置卡")?;
    if attempt.idempotency_key.len() != 36
        || attempt.credit.id.is_empty()
        || attempt.credit.id.len() > 512
        || attempt.owner.is_empty()
    {
        return Err("重置操作记录无效，已停止使用重置卡".into());
    }
    Ok(Some(attempt))
}
pub fn save(config: &Config, id: &str, attempt: &Attempt) -> Result<(), String> {
    storage::write_json(
        &file(config, id)?,
        &serde_json::to_value(attempt).map_err(|_| "重置操作无法编码")?,
    )
}
struct Rpc {
    child: tokio::process::Child,
    input: tokio::process::ChildStdin,
    output: tokio::process::ChildStdout,
    folder: PathBuf,
    pending: Vec<u8>,
    sequence: u64,
}
impl Drop for Rpc {
    fn drop(&mut self) {
        if let Some(pid) = self.child.id() {
            unsafe {
                libc::kill(-(pid as libc::pid_t), libc::SIGKILL);
            }
        }
        let _ = self.child.start_kill();
        let _ = std::fs::remove_dir_all(&self.folder);
    }
}
impl Rpc {
    async fn open(config: &Config, credentials: &Credentials) -> Result<Self, String> {
        storage::private_dir(&config.credentials_dir)?;
        let folder = config.credentials_dir.join(format!(
            ".reset-{}-{}",
            std::process::id(),
            crate::core::time::unix_duration().as_nanos()
        ));
        std::fs::create_dir(&folder).map_err(|_| "无法创建重置操作目录")?;
        storage::private_dir(&folder)?;
        let mut command = tokio::process::Command::new(&config.codex_binary);
        command
            .args([
                "app-server",
                "--listen",
                "stdio://",
                "-c",
                "cli_auth_credentials_store=\"ephemeral\"",
            ])
            .env("CODEX_HOME", &folder)
            .current_dir(&folder)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .process_group(0);
        for name in [
            "OPENAI_API_KEY",
            "CODEX_ACCESS_TOKEN",
            "CODEX_API_KEY",
            "CODEX_AUTH_JSON",
        ] {
            command.env_remove(name);
        }
        if let Some(proxy) = &config.proxy {
            command.env("HTTPS_PROXY", proxy).env("HTTP_PROXY", proxy);
        }
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(_) => {
                let _ = std::fs::remove_dir_all(&folder);
                return Err("无法启动 Codex 重置卡接口，请检查 codex_binary".into());
            }
        };
        let input = child.stdin.take().ok_or("重置操作输入不可用")?;
        let output = child.stdout.take().ok_or("重置操作输出不可用")?;
        let mut rpc = Self {
            child,
            input,
            output,
            folder,
            pending: Vec::new(),
            sequence: 0,
        };
        rpc.call("initialize",json!({"clientInfo":{"name":"pulsedeck_codex_quota","version":env!("CARGO_PKG_VERSION")},"capabilities":{"experimentalApi":true}})).await?;
        rpc.write(json!({"method":"initialized"})).await?;
        rpc.call("account/login/start",json!({"type":"chatgptAuthTokens","accessToken":credentials.access,"chatgptAccountId":credentials.account_id})).await?;
        Ok(rpc)
    }
    async fn write(&mut self, message: Value) -> Result<(), String> {
        let mut bytes = serde_json::to_vec(&message).map_err(|_| "重置操作无法编码")?;
        bytes.push(b'\n');
        tokio::time::timeout(Duration::from_secs(2), self.input.write_all(&bytes))
            .await
            .map_err(|_| "重置服务未响应")?
            .map_err(|_| "重置服务已结束".into())
    }
    async fn call(&mut self, method: &str, params: Value) -> Result<Value, String> {
        self.sequence += 1;
        let id = self.sequence;
        self.write(json!({"id":id,"method":method,"params":params}))
            .await?;
        tokio::time::timeout(Duration::from_secs(15),async {
            let mut buffer=[0u8;8192];
            loop {
                while let Some(end)=self.pending.iter().position(|b|*b==b'\n') {
                    let line:Vec<_>=self.pending.drain(..=end).collect();
                    let Ok(value)=serde_json::from_slice::<Value>(&line)else{continue};
                    if value["method"].as_str().is_some() && value.get("id").is_some() {
                        // Never send fresh credentials after an auth-context change.
                        self.write(json!({"id":value["id"],"error":{"code":-32000,"message":"Host credentials require renewal"}})).await?;
                    } else if value["id"]==id {
                        if value.get("error").is_some() { return Err("Codex 重置卡接口请求失败，请检查授权、网络及 CLI 版本".into()); }
                        return value.get("result").cloned().ok_or_else(||"重置卡接口响应无效".into());
                    }
                }
                let n=self.output.read(&mut buffer).await.map_err(|_|"重置服务响应中断")?;
                if n==0 {return Err("重置服务已结束".into());}
                self.pending.extend_from_slice(&buffer[..n]);
                if self.pending.len()>2*1024*1024 {return Err("重置卡接口响应超过限制".into());}
            }
        }).await.map_err(|_|"重置卡接口超时；已保留原操作，请稍后重试")?
    }
    async fn close(mut self) {
        if let Some(pid) = self.child.id() {
            unsafe {
                libc::kill(-(pid as libc::pid_t), libc::SIGTERM);
            }
        }
        let _ = tokio::time::timeout(Duration::from_millis(500), self.child.wait()).await;
        if self.child.id().is_some() {
            let _ = self.child.kill().await;
            let _ = self.child.wait().await;
        }
    }
}
pub struct Reply {
    pub outcome: Option<String>,
    pub limits: Option<Value>,
}
pub struct RequestError {
    pub message: String,
    pub submitted: bool,
    pub limits: Option<Value>,
}
pub async fn request(
    config: &Config,
    credentials: &Credentials,
    attempt: Option<&Attempt>,
    retry: bool,
) -> Result<Reply, RequestError> {
    let mut submitted = false;
    let mut observed_limits = None;
    let result = tokio::time::timeout(Duration::from_secs(65), async {
        let mut rpc = Rpc::open(config, credentials).await?;
        let result = async {
            let limits = rpc.call("account/rateLimits/read", json!({})).await?;
            observed_limits = Some(limits.clone());
            let Some(attempt) = attempt else {
                return Ok(Reply {
                    outcome: None,
                    limits: Some(limits),
                });
            };
            let mut quota = super::model::Record::default();
            quota.parse_rpc_limits(&limits)?;
            if !quota.can_use_reset(config.reset_below_percent) {
                return Err(format!(
                    "仅周限剩余低于 {}% 时可使用重置卡；当前额度未满足条件，未提交使用请求",
                    config.reset_below_percent
                ));
            }
            if !retry {
                let rows = limits["rateLimitResetCredits"]["credits"]
                    .as_array()
                    .ok_or("服务端未提供重置卡明细，未消耗卡片")?;
                let available = rows.iter().any(|r| {
                    r["id"].as_str() == Some(&attempt.credit.id)
                        && r["status"] == "available"
                        && r["resetType"] == "codexRateLimits"
                        && super::model::timestamp(&r["expiresAt"]).is_none_or(|t| t > now())
                });
                if !available {
                    return Err("所选重置卡已不可用；请刷新后重新确认，未改用其他卡片".into());
                }
            }
            submitted = true;
            let response = rpc
                .call(
                    "account/rateLimitResetCredit/consume",
                    json!({"idempotencyKey":attempt.idempotency_key,"creditId":attempt.credit.id}),
                )
                .await?;
            let outcome = response["outcome"]
                .as_str()
                .filter(|s| {
                    matches!(
                        *s,
                        "reset" | "alreadyRedeemed" | "nothingToReset" | "noCredit"
                    )
                })
                .ok_or("重置结果未知，已保留操作标识供安全重试")?
                .to_owned();
            let limits = rpc.call("account/rateLimits/read", json!({})).await.ok();
            Ok(Reply {
                outcome: Some(outcome),
                limits,
            })
        }
        .await;
        rpc.close().await;
        result
    })
    .await
    .unwrap_or_else(|_| Err("重置操作超时；请重试上次操作以确认结果".to_string()));
    result.map_err(|message| RequestError {
        message,
        submitted,
        limits: observed_limits,
    })
}
