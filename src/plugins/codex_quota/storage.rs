//! Plugin-owned credential vault. No tokens enter the presentation snapshot.
use super::{
    config::{expand, Config, CredentialStore},
    model::{now, safe, timestamp},
};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use serde_json::{json, Value};
use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    os::{
        fd::AsRawFd,
        unix::fs::{OpenOptionsExt, PermissionsExt},
    },
    path::{Path, PathBuf},
};

const MAX_JSON: u64 = 2 * 1024 * 1024;
pub fn read_json(path: &Path) -> Result<Value, String> {
    let file = File::open(path).map_err(|_| "无法读取账号文件".to_string())?;
    if file.metadata().map_err(|_| "无法读取文件属性")?.len() > MAX_JSON {
        return Err("账号文件过大".into());
    }
    let mut data = Vec::new();
    file.take(MAX_JSON + 1)
        .read_to_end(&mut data)
        .map_err(|_| "无法读取账号文件")?;
    serde_json::from_slice(&data).map_err(|_| "账号文件格式无效".into())
}
pub fn private_dir(path: &Path) -> Result<(), String> {
    fs::create_dir_all(path).map_err(|_| "无法创建凭据目录")?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))
        .map_err(|_| "无法设置目录权限".into())
}
pub fn write_json(path: &Path, value: &Value) -> Result<(), String> {
    let parent = path.parent().ok_or("文件路径无效")?;
    if !parent.exists() {
        private_dir(parent)?;
    }
    let temp = parent.join(format!(
        ".pd-{}-{}.tmp",
        std::process::id(),
        crate::core::time::unix_duration().as_nanos()
    ));
    let result = (|| {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temp)
            .map_err(|_| "无法创建临时凭据文件")?;
        serde_json::to_writer_pretty(&mut file, value).map_err(|_| "无法保存账号数据")?;
        file.write_all(b"\n").map_err(|_| "无法保存账号数据")?;
        file.sync_all().map_err(|_| "无法同步账号数据")?;
        fs::rename(&temp, path).map_err(|_| "无法替换账号文件")?;
        if let Ok(dir) = File::open(parent) {
            let _ = dir.sync_all();
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(temp);
    }
    result
}
pub(super) struct FileLock(File);
impl FileLock {
    fn acquire(path: &Path) -> Result<Self, String> {
        if let Some(parent) = path.parent() {
            if !parent.exists() {
                private_dir(parent)?;
            }
        }
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(path)
            .map_err(|_| "无法锁定账号存储")?;
        // Multiple accounts can finish OAuth renewal at the same instant.
        // Wait for these short fsync/rename transactions rather than dropping
        // an already rotated refresh token on a transient lock collision.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
                break;
            }
            if std::io::Error::last_os_error().raw_os_error() != Some(libc::EWOULDBLOCK)
                || std::time::Instant::now() >= deadline
            {
                return Err("账号存储繁忙，请稍后重试".into());
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        Ok(Self(file))
    }
}
impl Drop for FileLock {
    fn drop(&mut self) {
        unsafe {
            libc::flock(self.0.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

#[derive(Clone)]
pub struct Account {
    pub id: String,
    pub label: String,
    pub profile: PathBuf,
    pub is_default: bool,
}
#[derive(Clone)]
pub struct Credentials {
    pub file: PathBuf,
    pub raw: Value,
    pub access: String,
    pub refresh: String,
    pub key: String,
    pub account_id: String,
    pub expires: i64,
    pub subscription_until: Option<i64>,
    pub email: String,
}
pub fn jwt(token: &str) -> Value {
    if token.len() > 128 * 1024 {
        return Value::Null;
    }
    token
        .split('.')
        .nth(1)
        .and_then(|s| URL_SAFE_NO_PAD.decode(s.trim_end_matches('=')).ok())
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or(Value::Null)
}
impl Credentials {
    pub fn read(path: &Path) -> Result<Self, String> {
        // Owner processes can replace a file during publication; retry briefly
        // before interpreting a transient read/parse failure as lost credentials.
        let mut result = Err("找不到账号凭据，请重新授权".into());
        for attempt in 0..3 {
            result = fs::canonicalize(path)
                .map_err(|_| "找不到账号凭据，请重新授权".to_string())
                .and_then(|file| {
                    super::secrets::read(&file).and_then(|raw| Self::from_raw(file, raw))
                });
            if result.is_ok() {
                break;
            }
            if attempt < 2 {
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
        }
        result
    }
    pub fn from_raw(file: PathBuf, raw: Value) -> Result<Self, String> {
        let tokens = raw.get("tokens").unwrap_or(&raw);
        let access = tokens["access_token"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or("账号没有登录令牌，请重新授权")?
            .to_string();
        let id = jwt(tokens["id_token"].as_str().unwrap_or(""));
        let claims = jwt(&access);
        let auth = "https://api.openai.com/auth";
        let account_id = id[auth]["chatgpt_account_id"]
            .as_str()
            .or_else(|| claims[auth]["chatgpt_account_id"].as_str())
            .filter(|s| !s.is_empty())
            .ok_or("凭据缺少 ChatGPT 账号信息")?
            .to_string();
        let user = id[auth]["chatgpt_user_id"]
            .as_str()
            .or_else(|| claims[auth]["chatgpt_user_id"].as_str())
            .or_else(|| id["sub"].as_str())
            .ok_or("凭据缺少用户信息")?;
        let key = format!("{account_id}:{user}");
        let refresh = tokens["refresh_token"].as_str().unwrap_or("").to_string();
        let expires = claims["exp"].as_i64().unwrap_or(0);
        let subscription_until = timestamp(&id[auth]["chatgpt_subscription_active_until"]);
        let email = safe(id["email"].as_str().unwrap_or("Codex 账号"), 80);
        Ok(Self {
            file,
            raw,
            access,
            refresh,
            key,
            account_id,
            expires,
            subscription_until,
            email,
        })
    }
}
#[derive(Clone)]
pub struct Store {
    pub config: Config,
}
impl Store {
    pub fn new(config: Config) -> Self {
        Self { config }
    }
    pub fn active_file(&self) -> PathBuf {
        self.config.codex_home.join("auth.json")
    }
    pub fn active(&self) -> Option<Credentials> {
        Credentials::read(&self.active_file()).ok()
    }
    fn lock(&self) -> Result<FileLock, String> {
        FileLock::acquire(&self.config.accounts_file.with_extension("lock"))
    }
    pub(super) fn renewal_guard(&self) -> Result<FileLock, String> {
        FileLock::acquire(&self.config.accounts_file.with_extension("renew.lock"))
    }
    pub(super) fn redemption_guard(&self) -> Result<FileLock, String> {
        FileLock::acquire(&self.config.accounts_file.with_extension("reset.lock"))
    }
    pub fn owns(&self, path: &Path) -> bool {
        let Ok(root) = fs::canonicalize(&self.config.credentials_dir) else {
            return false;
        };
        let Ok(file) = fs::canonicalize(path) else {
            return false;
        };
        file.starts_with(&root)
            && file.file_name().is_some_and(|n| n == "auth.json")
            && file != fs::canonicalize(self.active_file()).unwrap_or_default()
    }
    fn write_profile(&self, path: &Path, raw: &Value) -> Result<(), String> {
        super::secrets::write(
            path,
            raw,
            self.config.credential_store == CredentialStore::Keyring,
        )
    }
    pub fn initialize_vault(&self) -> Result<(), String> {
        if self.config.credential_store != CredentialStore::Keyring {
            return Ok(());
        }
        let _renewal = self.renewal_guard()?;
        let _lock = self.lock()?;
        for account in self.accounts()? {
            if self.owns(&account.profile)
                && read_json(&account.profile)?["pulsedeck_secret"].is_null()
            {
                let credentials = Credentials::read(&account.profile)?;
                self.write_profile(&account.profile, &credentials.raw)?;
            }
        }
        Ok(())
    }
    fn document(&self) -> Result<Value, String> {
        if self.config.accounts_file.exists() {
            read_json(&self.config.accounts_file)
        } else {
            let accounts = if self.active_file().exists() {
                vec![
                    json!({"id":"default","label":"Codex","auth_file":self.active_file(),"default":true}),
                ]
            } else {
                Vec::new()
            };
            Ok(json!({"accounts":accounts}))
        }
    }
    pub fn accounts(&self) -> Result<Vec<Account>, String> {
        let doc = self.document()?;
        let entries = doc["accounts"]
            .as_array()
            .filter(|a| a.len() <= 12)
            .ok_or("账号配置必须为至多 12 个账号的列表")?;
        let mut ids = std::collections::HashSet::new();
        let mut files = std::collections::HashSet::new();
        let mut result = Vec::new();
        for (i, entry) in entries.iter().enumerate() {
            let id = entry["id"]
                .as_str()
                .map(str::trim)
                .map(str::to_owned)
                .unwrap_or_else(|| format!("account-{}", i + 1));
            if id.is_empty()
                || id.len() > 40
                || !id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
                || !ids.insert(id.clone())
            {
                return Err("账号标识无效或重复".into());
            }
            let profile = if let Some(file) = entry["auth_file"].as_str() {
                expand(Path::new(file))
            } else if let Some(home) = entry["codex_home"].as_str() {
                expand(Path::new(home)).join("auth.json")
            } else {
                return Err("账号缺少凭据路径".into());
            };
            let profile = fs::canonicalize(&profile).unwrap_or(profile);
            if !files.insert(profile.clone()) {
                return Err("多个账号不能共用凭据文件".into());
            }
            result.push(Account {
                id: id.clone(),
                label: safe(entry["label"].as_str().unwrap_or(&id), 80),
                profile,
                is_default: entry["default"].as_bool() == Some(true),
            });
        }
        if result.iter().filter(|a| a.is_default).count() > 1 {
            return Err("只能设置一个默认账号".into());
        }
        if !result.iter().any(|a| a.is_default) {
            if let Some(first) = result.first_mut() {
                first.is_default = true;
            }
        }
        Ok(result)
    }
    pub fn detach_legacy_live_file(&self) -> Result<(), String> {
        let Some(active) = self.active() else {
            return Ok(());
        };
        let accounts = self.accounts()?;
        if !accounts.iter().any(|a| a.profile == active.file) {
            return Ok(());
        }
        let _lock = self.lock()?;
        let mut doc = self.document()?;
        for (index, account) in accounts
            .iter()
            .enumerate()
            .filter(|(_, a)| a.profile == active.file)
        {
            let folder = self
                .config
                .credentials_dir
                .join(format!("saved-{}", account.id));
            private_dir(&folder)?;
            self.write_profile(&folder.join("auth.json"), &active.raw)?;
            let entry = &mut Self::entries(&mut doc)?[index];
            entry
                .as_object_mut()
                .ok_or("账号映射无效")?
                .remove("auth_file");
            entry["codex_home"] = json!(folder);
        }
        if Credentials::read(&active.file)?.raw != active.raw {
            return Err("Codex 登录发生变化，请重新打开卡片".into());
        }
        self.save_document(&doc)
    }
    pub fn credentials(&self, account: &Account) -> Result<Credentials, String> {
        let saved = Credentials::read(&account.profile)?;
        // The live file is authoritative for rotated tokens of the active account.
        Ok(self
            .active()
            .filter(|active| active.key == saved.key)
            .unwrap_or(saved))
    }
    pub fn save_tokens(
        &self,
        before: &Credentials,
        response: &Value,
    ) -> Result<Credentials, String> {
        let _lock = self.lock()?;
        let current = Credentials::read(&before.file)?;
        if current.key != before.key {
            return Err("凭据所属账号已变化，请重新刷新".into());
        }
        if current.raw != before.raw {
            return Ok(current);
        }
        let mut raw = current.raw.clone();
        let tokens = if raw.get("tokens").is_some() {
            raw.get_mut("tokens").ok_or("凭据格式无效")?
        } else {
            &mut raw
        };
        for key in ["access_token", "refresh_token", "id_token"] {
            if let Some(value) = response[key].as_str().filter(|s| !s.is_empty()) {
                tokens[key] = json!(value);
            }
        }
        raw["last_refresh"] = json!(glib::DateTime::now_utc()
            .and_then(|now| now.format_iso8601())
            .map(|s| s.to_string())
            .unwrap_or_else(|_| "1970-01-01T00:00:00Z".into()));
        let updated = Credentials::from_raw(before.file.clone(), raw.clone())?;
        if updated.key != before.key {
            return Err("令牌返回了不同账号，请重新授权".into());
        }
        if !self.owns(&before.file) {
            return Err("外部凭据应由所属程序续期".into());
        }
        self.write_profile(&before.file, &raw)?;
        if Credentials::read(&before.file)?.raw != raw {
            return Err("凭据写后校验失败".into());
        }
        Ok(updated)
    }
    pub fn preserve_active(&self, before: &Credentials) -> Result<(), String> {
        let _lock = self.lock()?;
        let current = self.active().ok_or("系统登录不可用")?;
        if current.key != before.key {
            return Err("系统登录已变化".into());
        }
        for account in self.accounts()? {
            if self.owns(&account.profile)
                && Credentials::read(&account.profile).is_ok_and(|c| c.key == current.key)
            {
                self.write_profile(&account.profile, &current.raw)?;
            }
        }
        Ok(())
    }
    fn journal_file(&self) -> PathBuf {
        self.config.credentials_dir.join(".switch.json")
    }
    pub fn recover_switch(&self) -> Result<(), String> {
        if !self.journal_file().exists() {
            return Ok(());
        }
        let _guard = self.renewal_guard()?;
        let _lock = self.lock()?;
        self.recover_switch_locked()
    }
    fn recover_switch_locked(&self) -> Result<(), String> {
        let path = self.journal_file();
        if !path.exists() {
            return Ok(());
        }
        let journal = super::secrets::read(&path)?;
        if journal["version"] != 1 || journal["target"] != json!(self.active_file()) {
            return Err("切换恢复记录与当前配置不匹配，已停止写入".into());
        }
        let doc = self.document()?;
        if doc != journal["before_mapping"] && doc != journal["after_mapping"] {
            return Err("账号列表在切换中被外部修改，已保留恢复记录，请检查配置".into());
        }
        let live = if self.active_file().exists() {
            read_json(&self.active_file())?
        } else {
            Value::Null
        };
        let after = Credentials::from_raw(self.active_file(), journal["after_auth"].clone())?;
        let switched = live == journal["after_auth"]
            || Credentials::from_raw(self.active_file(), live.clone())
                .is_ok_and(|c| c.key == after.key);
        let desired = if switched {
            &journal["after_mapping"]
        } else if live == journal["before_auth"] {
            &journal["before_mapping"]
        } else {
            return Err("系统登录在切换中被外部修改，已保留恢复记录，未覆盖登录".into());
        };
        self.save_document(desired)?;
        if self.document()? != *desired {
            return Err("切换配置写后校验失败".into());
        }
        super::secrets::delete(&path)
    }
    fn entries(doc: &mut Value) -> Result<&mut Vec<Value>, String> {
        doc["accounts"]
            .as_array_mut()
            .ok_or_else(|| "账号映射格式无效".into())
    }
    fn save_document(&self, doc: &Value) -> Result<(), String> {
        write_json(&self.config.accounts_file, doc)
    }
    pub fn register(&self, path: &Path, replacing: Option<&str>) -> Result<String, String> {
        let credentials = Credentials::read(path)?;
        let _renewal = self.renewal_guard()?;
        let _lock = self.lock()?;
        if self.journal_file().exists() {
            return Err("存在待恢复的切换，请重新打开卡片后重试".into());
        }
        let accounts = self.accounts()?;
        let existing = accounts
            .iter()
            .find(|a| Credentials::read(&a.profile).is_ok_and(|c| c.key == credentials.key));
        if let Some(id) = replacing {
            let target = accounts.iter().find(|a| a.id == id).ok_or("账号已被移除")?;
            if Credentials::read(&target.profile)?.key != credentials.key {
                return Err("授权账号与待续期账号不一致，原账号未更改".into());
            }
        }
        if let Some(account) = existing {
            let target = self.credentials(account)?;
            if self.owns(&account.profile) {
                self.write_profile(&account.profile, &credentials.raw)?;
            } else {
                return Err("外部凭据请在所属程序中重新授权".into());
            }
            if account.profile != target.file
                && target.file == fs::canonicalize(self.active_file()).unwrap_or_default()
            {
                // Explicit reauthorization is allowed to replace the system login,
                // but never a file changed while the device flow was completing.
                if Credentials::read(&target.file)?.raw != target.raw {
                    return Err("系统登录已变化，请重试".into());
                }
                write_json(&target.file, &credentials.raw)?;
            }
            return Ok(format!("已更新授权：{}", account.label));
        }
        if replacing.is_some() {
            return Err("未找到原账号，原凭据未更改".into());
        }
        if accounts.len() >= 12 {
            return Err("最多支持 12 个账号".into());
        }
        private_dir(&self.config.credentials_dir)?;
        let id = format!("account-{}", crate::core::time::unix_duration().as_millis());
        let folder = self.config.credentials_dir.join(&id);
        if folder.exists() {
            return Err("账号保存冲突，请重试".into());
        }
        private_dir(&folder)?;
        let mut doc = self.document()?;
        self.write_profile(&folder.join("auth.json"), &credentials.raw)?;
        Self::entries(&mut doc)?.push(json!({"id":id,"label":credentials.email,"codex_home":folder,"default":accounts.is_empty()}));
        if let Err(error) = self.save_document(&doc) {
            let _ = super::secrets::delete(&folder.join("auth.json"));
            let _ = fs::remove_dir_all(folder);
            return Err(error);
        }
        Ok(format!("已添加账号：{}", credentials.email))
    }
    pub fn switch(&self, id: &str) -> Result<String, String> {
        let _renewal = self.renewal_guard()?;
        let _lock = self.lock()?;
        self.recover_switch_locked()?;
        let config_file = self.config.codex_home.join("config.toml");
        if config_file.exists() {
            let config: toml::Value = fs::read_to_string(&config_file)
                .map_err(|_| "无法读取 Codex 配置")?
                .parse()
                .map_err(|_| "Codex 配置格式无效")?;
            if config
                .get("cli_auth_credentials_store")
                .and_then(toml::Value::as_str)
                .is_some_and(|s| s != "file")
            {
                return Err("快速切换需要 Codex 使用 file 凭据存储".into());
            }
            if config
                .get("forced_chatgpt_workspace_id")
                .and_then(toml::Value::as_str)
                .is_some_and(|required| {
                    self.accounts()
                        .ok()
                        .and_then(|accounts| accounts.into_iter().find(|a| a.id == id))
                        .and_then(|account| self.credentials(&account).ok())
                        .is_none_or(|c| c.account_id != required)
                })
            {
                return Err("所选账号不符合 Codex 的工作区限制".into());
            }
            if config
                .get("forced_login_method")
                .and_then(toml::Value::as_str)
                == Some("api")
            {
                return Err("Codex 配置限制了登录方式".into());
            }
        }
        let accounts = self.accounts()?;
        let selected = accounts.iter().find(|a| a.id == id).ok_or("账号已被移除")?;
        let next = self.credentials(selected)?;
        if next.expires == 0 || next.expires <= now() + 60 {
            return Err("目标账号凭据需要续期，请重新授权后再切换".into());
        }
        let original = if self.active_file().exists() {
            Some(Credentials::read(&self.active_file())?)
        } else {
            None
        };
        let mut doc = self.document()?;
        let before_mapping = doc.clone();
        private_dir(&self.config.credentials_dir)?;
        // Archive every legacy live-file alias before changing the CLI identity.
        for (i, account) in accounts.iter().enumerate() {
            let entry = &mut Self::entries(&mut doc)?[i];
            if original.as_ref().is_some_and(|c| c.file == account.profile) {
                let folder = self
                    .config
                    .credentials_dir
                    .join(format!("saved-{}", account.id));
                private_dir(&folder)?;
                self.write_profile(
                    &folder.join("auth.json"),
                    &original.as_ref().ok_or("当前账号不可用")?.raw,
                )?;
                entry
                    .as_object_mut()
                    .ok_or("账号映射无效")?
                    .remove("auth_file");
                entry["codex_home"] = json!(folder);
            } else if let Some(current) = &original {
                if Credentials::read(&account.profile).is_ok_and(|c| c.key == current.key) {
                    if !self.owns(&account.profile) {
                        return Err("不能覆盖由其他程序管理的凭据，请先重新添加为独立账号".into());
                    }
                    self.write_profile(&account.profile, &current.raw)?;
                }
            }
            entry["default"] = json!(account.id == id);
        }
        if let Some(current) = &original {
            let known = accounts
                .iter()
                .any(|a| Credentials::read(&a.profile).is_ok_and(|c| c.key == current.key));
            if !known {
                if accounts.len() >= 12 {
                    return Err("当前 Codex 账号未登记且账号列表已满，请先保存原账号".into());
                }
                let previous_id =
                    format!("previous-{}", crate::core::time::unix_duration().as_nanos());
                let folder = self.config.credentials_dir.join(&previous_id);
                private_dir(&folder)?;
                self.write_profile(&folder.join("auth.json"), &current.raw)?;
                Self::entries(&mut doc)?.push(json!({"id":previous_id,"label":current.email,"codex_home":folder,"default":false}));
            }
            if Credentials::read(&current.file)?.raw != current.raw {
                return Err("Codex 登录刚发生变化，请重新点击切换".into());
            }
        }
        let target = original
            .as_ref()
            .map(|c| c.file.clone())
            .unwrap_or_else(|| self.active_file());
        // Durable intent precedes the live replacement. Recovery completes only
        // a matching transition and never overwrites an unrelated external login.
        let journal = json!({"version":1,"target":self.active_file(),"before_mapping":before_mapping,"after_mapping":doc,"before_auth":original.as_ref().map(|c|c.raw.clone()),"after_auth":next.raw});
        super::secrets::write(
            &self.journal_file(),
            &journal,
            self.config.credential_store == CredentialStore::Keyring,
        )?;
        let unchanged = match &original {
            Some(current) => Credentials::read(&target)?.raw == current.raw,
            None => !target.exists(),
        };
        if !unchanged {
            super::secrets::delete(&self.journal_file())?;
            return Err("系统登录刚发生变化，已取消切换".into());
        }
        if Credentials::read(&selected.profile)?.raw != next.raw {
            return Err("目标账号已变化，已保留恢复记录".into());
        }
        write_json(&target, &next.raw)?;
        self.recover_switch_locked()?;
        Ok(format!(
            "已保存 {} 的 CLI 登录凭据。使用常驻后端时，请点击“重启 Codex 后端”加载新凭据。",
            selected.label
        ))
    }
    pub fn rename(&self, id: &str, label: &str) -> Result<(), String> {
        let label = safe(label.trim(), 80);
        if label.is_empty() {
            return Err("账号名称不能为空".into());
        }
        let _lock = self.lock()?;
        if self.journal_file().exists() {
            return Err("存在待恢复的切换，请重新打开卡片后重试".into());
        }
        let accounts = self.accounts()?;
        let index = accounts
            .iter()
            .position(|a| a.id == id)
            .ok_or("账号已被移除")?;
        let mut doc = self.document()?;
        Self::entries(&mut doc)?[index]["label"] = json!(label);
        self.save_document(&doc)
    }
    pub fn remove(&self, id: &str, delete_credentials: bool) -> Result<(), String> {
        let _renewal = self.renewal_guard()?;
        let _lock = self.lock()?;
        if super::reset::load(&self.config, id)?.is_some_and(|a| a.outcome.is_none()) {
            return Err("上次重置结果尚未确认，请先重试原操作再移除账号".into());
        }
        if self.journal_file().exists() {
            return Err("存在待恢复的切换，请重新打开卡片后重试".into());
        }
        let accounts = self.accounts()?;
        let index = accounts
            .iter()
            .position(|a| a.id == id)
            .ok_or("账号已被移除")?;
        let target = Credentials::read(&accounts[index].profile).ok();
        if self.active_file().exists() && (self.active().is_none() || target.is_none()) {
            return Err("无法核对当前登录与目标账号，已停止移除；请先修复凭据或解锁密钥环".into());
        }
        if delete_credentials && !self.owns(&accounts[index].profile) {
            return Err("只能删除插件托管目录中的凭据；外部凭据请使用仅移除列表".into());
        }
        if delete_credentials {
            let marker = read_json(&accounts[index].profile)?;
            if let Some(secret) = marker["pulsedeck_secret"].as_str() {
                if accounts.iter().enumerate().any(|(i, a)| {
                    i != index
                        && read_json(&a.profile)
                            .is_ok_and(|v| v["pulsedeck_secret"].as_str() == Some(secret))
                }) {
                    return Err("其他账号仍引用此密钥环凭据，请使用仅移除列表".into());
                }
            }
        }
        if self
            .active()
            .zip(target)
            .is_some_and(|(a, b)| a.key == b.key)
        {
            return Err("请先切换 Codex 登录账号，再移除当前账号".into());
        }
        let mut doc = self.document()?;
        let entries = Self::entries(&mut doc)?;
        entries.remove(index);
        if !entries.iter().any(|e| e["default"].as_bool() == Some(true)) {
            if let Some(first) = entries.first_mut() {
                first["default"] = json!(true);
            }
        }
        // Publish the mapping first: a crash may leave unused credentials, never a broken selectable account.
        self.save_document(&doc)?;
        if delete_credentials {
            super::secrets::delete(&accounts[index].profile)
                .map_err(|_| "账号已移除，但本地凭据清理失败；凭据文件已保留")?;
            if let Some(parent) = accounts[index].profile.parent() {
                let _ = fs::remove_dir(parent);
            }
        }
        Ok(())
    }
}
