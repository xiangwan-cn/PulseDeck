//! Official app-server device-code flow; CLI is used only for authorization.
//! Quota collection never starts a CLI process or invokes an external script.
use super::{model::safe, service::Service, storage};
use serde_json::{json, Value};
use std::{path::PathBuf, sync::Arc, time::Duration};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_util::sync::CancellationToken;

#[derive(Clone)]
pub enum Event {
    Code(String, String),
    Finished(Result<String, String>),
}
struct Staging(PathBuf);
impl Drop for Staging {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
async fn send(input: &mut tokio::process::ChildStdin, message: Value) -> Result<(), String> {
    let mut bytes = serde_json::to_vec(&message).map_err(|_| "登录消息无法编码")?;
    bytes.push(b'\n');
    tokio::time::timeout(Duration::from_secs(2), input.write_all(&bytes))
        .await
        .map_err(|_| "登录服务未响应")?
        .map_err(|_| "登录服务已结束".into())
}
/// Let Codex own renewal of the shared system auth.json. This RPC never starts
/// an interactive login, browser, thread or model request.
pub async fn refresh_system(
    service: &storage::Store,
    expected: &storage::Credentials,
) -> Result<storage::Credentials, String> {
    let mut command = tokio::process::Command::new(&service.config.codex_binary);
    command
        .args(["app-server", "--listen", "stdio://"])
        .env("CODEX_HOME", &service.config.codex_home)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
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
    if let Some(proxy) = &service.config.proxy {
        command.env("HTTPS_PROXY", proxy).env("HTTP_PROXY", proxy);
    }
    let mut child = command
        .spawn()
        .map_err(|_| "无法启动 Codex 完成系统账号续期，请检查 codex_binary")?;
    let pid = child.id();
    let result=tokio::time::timeout(Duration::from_secs(30),async {
        let mut input=child.stdin.take().ok_or("无法连接系统续期服务")?;
        let mut output=child.stdout.take().ok_or("无法读取系统续期服务")?;
        send(&mut input,json!({"id":1,"method":"initialize","params":{"clientInfo":{"name":"pulsedeck_codex_quota","version":env!("CARGO_PKG_VERSION")}}})).await?;
        let mut pending=Vec::new();let mut buffer=[0u8;4096];
        loop {
            let count=output.read(&mut buffer).await.map_err(|_| "系统续期响应中断")?;
            if count==0 { return Err("系统续期服务已结束，请在 Codex 中重新登录".into()); }
            pending.extend_from_slice(&buffer[..count]);
            if pending.len()>256*1024 { return Err("系统续期响应超过限制".into()); }
            while let Some(end)=pending.iter().position(|b|*b==b'\n') {
                let line:Vec<_>=pending.drain(..=end).collect();
                let Ok(message)=serde_json::from_slice::<Value>(&line) else { continue; };
                if message["id"]==1 {
                    if message.get("error").is_some() { return Err("Codex 不支持系统续期接口，请更新 CLI".into()); }
                    send(&mut input,json!({"method":"initialized"})).await?;
                    let current=service.active().ok_or("系统登录不可用")?;
                    if current.key!=expected.key { return Err("系统登录已变化，取消续期".into()); }
                    if current.raw!=expected.raw && current.expires>super::model::now()+60 { return Ok(current); }
                    send(&mut input,json!({"id":2,"method":"account/read","params":{"refreshToken":true}})).await?;
                } else if message["id"]==2 {
                    if message.get("error").is_some() { return Err("Codex 未能续期系统账号，请在 Codex 中检查网络或重新登录".into()); }
                    let current=service.active().ok_or("系统续期后凭据不可用")?;
                    if current.key!=expected.key { return Err("系统登录已变化，续期结果已丢弃".into()); }
                    if current.expires<=super::model::now()+60 { return Err("系统账号尚未完成续期，请在 Codex 中重新登录".into()); }
                    return Ok(current);
                }
            }
        }
    }).await.unwrap_or_else(|_|Err("系统账号续期超时，请稍后重试".into()));
    if let Some(pid) = pid {
        unsafe {
            libc::kill(-(pid as libc::pid_t), libc::SIGTERM);
        }
    }
    let _ = tokio::time::timeout(Duration::from_millis(500), child.wait()).await;
    if let Some(pid) = pid {
        unsafe {
            libc::kill(-(pid as libc::pid_t), libc::SIGKILL);
        }
    }
    let _ = child.kill().await;
    let _ = child.wait().await;
    result
}
pub async fn run(
    service: Arc<Service>,
    replacing: Option<String>,
    cancel: CancellationToken,
    events: async_channel::Sender<Event>,
) {
    let result = login(&service, replacing, &cancel, &events).await;
    if !cancel.is_cancelled() {
        let _ = events.send(Event::Finished(result)).await;
    }
}
async fn login(
    service: &Arc<Service>,
    replacing: Option<String>,
    cancel: &CancellationToken,
    events: &async_channel::Sender<Event>,
) -> Result<String, String> {
    storage::private_dir(&service.store.config.credentials_dir)?;
    let folder = service.store.config.credentials_dir.join(format!(
        ".login-{}-{}",
        std::process::id(),
        crate::core::time::unix_duration().as_nanos()
    ));
    std::fs::create_dir(&folder).map_err(|_| "无法创建登录目录")?;
    storage::private_dir(&folder)?;
    let _staging = Staging(folder.clone());
    let mut command = tokio::process::Command::new(&service.store.config.codex_binary);
    command
        .args([
            "app-server",
            "--listen",
            "stdio://",
            "-c",
            "cli_auth_credentials_store=\"file\"",
        ])
        .env("CODEX_HOME", &folder)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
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
    if let Some(proxy) = &service.store.config.proxy {
        command.env("HTTPS_PROXY", proxy).env("HTTP_PROXY", proxy);
    }
    let mut child = command
        .spawn()
        .map_err(|_| "无法启动 Codex CLI，请配置 codex_binary".to_string())?;
    let pid = child.id();
    let result=async {
        let mut input=child.stdin.take().ok_or("无法连接登录服务")?;
        let mut output=child.stdout.take().ok_or("无法读取登录服务")?;
        send(&mut input,json!({"id":1,"method":"initialize","params":{"clientInfo":{"name":"pulsedeck_codex_quota","version":env!("CARGO_PKG_VERSION")},"capabilities":{"experimentalApi":false}}})).await?;
        let mut pending=Vec::new();let mut buffer=[0u8;4096];let mut login_id:Option<String>=None;
        let deadline=tokio::time::sleep(Duration::from_secs(240));tokio::pin!(deadline);
        loop{
            let count=tokio::select!{
                _=cancel.cancelled()=>{
                    if let Some(id)=&login_id{let _=send(&mut input,json!({"id":4,"method":"account/login/cancel","params":{"loginId":id}})).await;}
                    return Err("已取消授权".into());
                },
                _=&mut deadline=>return Err("设备码已超时，请重新授权".into()),
                read=output.read(&mut buffer)=>read.map_err(|_|"读取登录服务失败")?,
            };
            if count==0{return Err("登录服务已结束，请重试".into());}
            pending.extend_from_slice(&buffer[..count]);
            if pending.len()>256*1024{return Err("登录服务响应过大".into());}
            while let Some(end)=pending.iter().position(|b|*b==b'\n'){
                let line:Vec<u8>=pending.drain(..=end).collect();
                let Ok(message)=serde_json::from_slice::<Value>(&line)else{continue};
                if message["id"]==1{
                    if message.get("error").is_some(){return Err("登录服务初始化失败".into());}
                    send(&mut input,json!({"method":"initialized"})).await?;
                    send(&mut input,json!({"id":2,"method":"account/login/start","params":{"type":"chatgptDeviceCode"}})).await?;
                }else if message["id"]==2{
                    let value=&message["result"];
                    let code=value["userCode"].as_str().filter(|s|!s.is_empty()&&s.len()<=64).ok_or("无法获取设备码，请确认已启用设备码登录")?;
                    let url=value["verificationUrl"].as_str().filter(|s|*s=="https://auth.openai.com/codex/device").ok_or("登录服务返回了未知授权地址")?;
                    login_id=Some(value["loginId"].as_str().ok_or("设备码登录标识无效")?.to_owned());
                    events.send(Event::Code(safe(code,64),url.to_string())).await.map_err(|_|"登录窗口已关闭")?;
                }else if message["method"]=="account/login/completed"{
                    if message["params"]["loginId"].as_str()!=login_id.as_deref(){continue;}
                    if message["params"]["success"]!=true{return Err("授权未完成，请重试".into());}
                    // Once registration begins, finish its short atomic transaction
                    // before dropping the staging directory, even if the UI closes.
                    return service.register(folder.join("auth.json"),replacing,cancel).await;
                }
            }
        }
    }.await;
    if let Some(pid) = pid {
        unsafe {
            libc::kill(-(pid as libc::pid_t), libc::SIGTERM);
        }
    }
    let _ = tokio::time::timeout(Duration::from_millis(500), child.wait()).await;
    if let Some(pid) = pid {
        unsafe {
            libc::kill(-(pid as libc::pid_t), libc::SIGKILL);
        }
    }
    let _ = child.kill().await;
    let _ = child.wait().await;
    result
}
