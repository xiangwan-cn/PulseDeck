//! Shared native request lifecycle: bounded account concurrency, one batch in
//! flight, proactive OAuth renewal, adaptive quota cache and low-rate details.
use super::{
    config::Config,
    model::{now, ErrorKind, Record},
    storage::{self, Account, Credentials, Store},
};
use futures_util::{stream, StreamExt};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, LazyLock, Mutex, Weak,
    },
    time::Duration,
};
use tokio::sync::{watch, Notify};
use tokio_util::sync::CancellationToken;

const USAGE: &str = "https://chatgpt.com/backend-api/wham/usage";
const DETAILS: &str = "https://chatgpt.com/backend-api/wham/rate-limit-reset-credits";
const TOKEN: &str = "https://auth.openai.com/oauth/token";
const CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
// Share token-renewal locks across services during page/config rebuilds.
static RENEWALS: LazyLock<Mutex<HashMap<std::path::PathBuf, Weak<tokio::sync::Mutex<()>>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
fn renewal_lock(file: &std::path::Path) -> Arc<tokio::sync::Mutex<()>> {
    let mut locks = RENEWALS.lock().unwrap_or_else(|e| e.into_inner());
    locks.retain(|_, lock| lock.strong_count() > 0);
    if let Some(lock) = locks.get(file).and_then(Weak::upgrade) {
        return lock;
    }
    let lock = Arc::new(tokio::sync::Mutex::new(()));
    locks.insert(file.to_path_buf(), Arc::downgrade(&lock));
    lock
}
#[derive(Clone)]
pub struct Row {
    pub id: String,
    pub label: String,
    pub active: bool,
    pub is_default: bool,
    pub record: Record,
    pub pending_reset: Option<super::reset::Attempt>,
    pub reset_retry_at: i64,
}
#[derive(Clone, Default)]
pub struct Snapshot {
    pub rows: Vec<Row>,
    pub busy: bool,
    pub message: String,
}
struct Failure {
    message: String,
    retry_at: i64,
    kind: ErrorKind,
}
impl Failure {
    fn new(message: &str, seconds: i64) -> Self {
        Self {
            message: message.into(),
            retry_at: now() + seconds,
            kind: ErrorKind::Local,
        }
    }
    fn kind(mut self, kind: ErrorKind) -> Self {
        self.kind = kind;
        self
    }
    fn apply(self, record: &mut Record) {
        record.failures = record.failures.saturating_add(1);
        let base = (self.retry_at - now()).max(1);
        let seconds = if matches!(
            self.kind,
            ErrorKind::Network | ErrorKind::Server | ErrorKind::InvalidResponse
        ) {
            let delay =
                (base.saturating_mul(1_i64 << record.failures.saturating_sub(1).min(5))).min(900);
            let jitter = crate::core::time::unix_duration().subsec_nanos() as i64 % (delay / 5 + 1);
            delay + jitter
        } else {
            base
        };
        record.retry_at = now() + seconds;
        record.error = Some(self.message);
        record.error_kind = self.kind;
    }
}
pub struct Service {
    pub store: Store,
    client: reqwest::Client,
    records: Mutex<HashMap<String, Record>>,
    operation: tokio::sync::Mutex<()>,
    forced_generation: AtomicU64,
    updates: watch::Sender<Snapshot>,
    pub wake: Notify,
    pub card_visible: AtomicBool,
    pub dialog_visible: AtomicBool,
    pub runtime_allowed: AtomicBool,
    pub cancellation: CancellationToken,
}
impl Service {
    pub fn new(config: Config, cancellation: CancellationToken) -> Result<Arc<Self>, String> {
        let mut builder = reqwest::Client::builder()
            .user_agent("PulseDeck-CodexQuota")
            .connect_timeout(Duration::from_secs(3))
            .timeout(Duration::from_secs(config.timeout_seconds))
            .redirect(reqwest::redirect::Policy::none())
            .pool_idle_timeout(Duration::from_secs(60));
        if let Some(proxy) = &config.proxy {
            builder = builder.proxy(reqwest::Proxy::all(proxy).map_err(|_| "代理配置无效")?);
        }
        let client = builder.build().map_err(|_| "无法初始化 Codex 请求客户端")?;
        let mut records: HashMap<String, Record> = storage::read_json(&config.cache_file)
            .ok()
            .and_then(|v| serde_json::from_value(v["accounts"].clone()).ok())
            .unwrap_or_default();
        let (updates, _) = watch::channel(Snapshot::default());
        let store = Store::new(config);
        store.recover_switch()?;
        store.detach_legacy_live_file()?;
        store.initialize_vault()?;
        // A process can stop after the server result is durable but before the
        // new quota snapshot is saved. Never keep waiting on that old window.
        for account in store.accounts()? {
            if let (Some(record), Ok(Some(attempt))) = (
                records.get_mut(&account.id),
                super::reset::load(&store.config, &account.id),
            ) {
                if record.identity == attempt.owner
                    && attempt.completed_at >= record.fetched_at
                    && matches!(
                        attempt.outcome.as_deref(),
                        Some("reset" | "alreadyRedeemed" | "nothingToReset" | "noCredit")
                    )
                {
                    record.refresh_required = true;
                }
            }
        }
        let result = Arc::new(Self {
            store,
            client,
            records: Mutex::new(records),
            operation: tokio::sync::Mutex::new(()),
            forced_generation: AtomicU64::new(0),
            updates,
            wake: Notify::new(),
            card_visible: AtomicBool::new(false),
            dialog_visible: AtomicBool::new(false),
            runtime_allowed: AtomicBool::new(true),
            cancellation,
        });
        result.publish(false, None);
        Ok(result)
    }
    fn records(&self) -> std::sync::MutexGuard<'_, HashMap<String, Record>> {
        self.records.lock().unwrap_or_else(|e| e.into_inner())
    }
    pub fn subscribe(&self) -> watch::Receiver<Snapshot> {
        self.updates.subscribe()
    }
    pub fn snapshot(&self) -> Snapshot {
        self.updates.borrow().clone()
    }
    pub fn notice(&self, message: String) {
        self.publish(false, Some(message));
    }
    fn publish(&self, busy: bool, message: Option<String>) {
        let mut snapshot = self.snapshot();
        snapshot.busy = busy;
        if let Some(message) = message {
            snapshot.message = message;
        }
        match self.store.accounts() {
            Ok(accounts) => {
                let active = self.store.active().map(|c| c.key);
                let records = self.records();
                snapshot.rows = accounts
                    .into_iter()
                    .map(|account| {
                        let credential = Credentials::read(&account.profile).ok();
                        let active = credential
                            .as_ref()
                            .is_some_and(|c| Some(&c.key) == active.as_ref());
                        let record = records
                            .get(&account.id)
                            .filter(|r| credential.as_ref().is_some_and(|c| c.key == r.identity))
                            .cloned()
                            .unwrap_or_default();
                        let reset_attempt = super::reset::load(&self.store.config, &account.id)
                            .ok()
                            .flatten()
                            .filter(|a| credential.as_ref().is_some_and(|c| c.key == a.owner));
                        let reset_retry_at =
                            reset_attempt.as_ref().map(|a| a.retry_at).unwrap_or(0);
                        let pending_reset = reset_attempt.filter(|a| a.outcome.is_none());
                        Row {
                            id: account.id.clone(),
                            label: account.label,
                            active,
                            is_default: account.is_default,
                            record,
                            pending_reset,
                            reset_retry_at,
                        }
                    })
                    .collect();
            }
            Err(error) => {
                snapshot.message = error;
                snapshot.rows.clear();
            }
        }
        self.updates.send_replace(snapshot);
    }
    async fn response_json(mut response: reqwest::Response) -> Result<Value, Failure> {
        let mut bytes = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| Failure::new("网络响应中断", 30).kind(ErrorKind::Network))?
        {
            if bytes.len() + chunk.len() > 2 * 1024 * 1024 {
                return Err(Failure::new("服务响应超过限制", 60).kind(ErrorKind::InvalidResponse));
            }
            bytes.extend_from_slice(&chunk);
        }
        serde_json::from_slice(&bytes)
            .map_err(|_| Failure::new("服务响应无法解析", 30).kind(ErrorKind::InvalidResponse))
    }
    fn rejected(response: &reqwest::Response) -> Failure {
        let status = response.status().as_u16();
        if status == 401 {
            return Failure::new("登录授权失效，请重新授权", 600).kind(ErrorKind::Authentication);
        }
        if status == 429 {
            let delay = response
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|h| h.to_str().ok())
                .and_then(|s| {
                    s.parse::<i64>().ok().or_else(|| {
                        httpdate::parse_http_date(s).ok().map(|d| {
                            d.duration_since(std::time::SystemTime::now())
                                .map(|d| d.as_secs() as i64)
                                .unwrap_or(0)
                        })
                    })
                })
                .unwrap_or(60)
                .clamp(5, 3600);
            return Failure::new("服务限流，等待后重试", delay).kind(ErrorKind::RateLimit);
        }
        Failure::new(
            &format!("额度请求失败（HTTP {status}）"),
            if status >= 500 { 30 } else { 60 },
        )
        .kind(if status >= 500 {
            ErrorKind::Server
        } else {
            ErrorKind::Local
        })
    }
    async fn renew(&self, before: Credentials) -> Result<Credentials, Failure> {
        let client = self.client.clone();
        let store = self.store.clone();
        // Dropping a page's request must not abandon a token exchange after
        // the server has rotated its grant. The bounded transaction completes
        // and persists independently; a replacement service adopts its result.
        tokio::spawn(async move { Self::renew_inner(client, store, before).await })
            .await
            .map_err(|_| Failure::new("令牌续期未能完成，请稍后重试", 30))?
    }
    async fn renew_inner(
        client: reqwest::Client,
        store: Store,
        before: Credentials,
    ) -> Result<Credentials, Failure> {
        let lock = renewal_lock(&before.file);
        let _renewal = lock.lock().await;
        let lock_store = store.clone();
        let _process_guard = tokio::task::spawn_blocking(move || lock_store.renewal_guard())
            .await
            .map_err(|_| Failure::new("无法获取续期锁", 30))?
            .map_err(|e| Failure::new(&e, 30))?;
        let current = Credentials::read(&before.file).map_err(|e| Failure::new(&e, 60))?;
        if current.key != before.key {
            return Err(Failure::new("登录账号已变化，请重新刷新", 5));
        }
        if current.raw != before.raw {
            return Ok(current);
        }
        if store.active().is_some_and(|c| c.key == current.key) {
            let renewed = super::login::refresh_system(&store, &current)
                .await
                .map_err(|e| Failure::new(&e, 60))?;
            store
                .preserve_active(&renewed)
                .map_err(|e| Failure::new(&e, 60))?;
            return Ok(renewed);
        }
        if !store.owns(&current.file) {
            return Err(
                Failure::new("外部账号凭据需要由所属程序续期", 600).kind(ErrorKind::Authentication)
            );
        }
        if current.refresh.is_empty() {
            return Err(
                Failure::new("登录令牌到期，请重新授权", 600).kind(ErrorKind::Authentication)
            );
        }
        let response=client.post(TOKEN).json(&json!({"grant_type":"refresh_token","refresh_token":current.refresh,"client_id":CLIENT_ID}))
            .send().await.map_err(|_|Failure::new("令牌续期网络失败",30).kind(ErrorKind::Network))?;
        if !response.status().is_success() {
            if let Ok(latest) = Credentials::read(&before.file) {
                if latest.key == before.key && latest.raw != before.raw {
                    return Ok(latest);
                }
            }
            if response.status().as_u16() == 400 {
                let body = Self::response_json(response).await?;
                let code = body["error"]
                    .as_str()
                    .or_else(|| body["error"]["code"].as_str())
                    .unwrap_or("");
                return Err(match code {
                    "invalid_grant"
                    | "refresh_token_reused"
                    | "refresh_token_expired"
                    | "refresh_token_invalidated" => {
                        Failure::new("登录授权已过期或撤销，请重新授权", 600)
                            .kind(ErrorKind::Authentication)
                    }
                    "temporarily_unavailable" | "server_error" => {
                        Failure::new("授权服务暂不可用，稍后重试", 30).kind(ErrorKind::Server)
                    }
                    _ => Failure::new("续期请求被拒绝，请检查 CLI 兼容性或重新授权", 300),
                });
            }
            return Err(Self::rejected(&response));
        }
        let body = Self::response_json(response).await?;
        if body["access_token"].as_str().is_none_or(|s| s.is_empty()) {
            return Err(Failure::new("续期响应无效，稍后重试", 60).kind(ErrorKind::InvalidResponse));
        }
        store
            .save_tokens(&current, &body)
            .map_err(|e| Failure::new(&e, 60))
    }
    async fn fresh(&self, account: &Account) -> Result<Credentials, Failure> {
        let credentials = self
            .store
            .credentials(account)
            .map_err(|e| Failure::new(&e, 60))?;
        if credentials.expires > 0 && credentials.expires <= now() + 60 {
            self.renew(credentials).await
        } else {
            Ok(credentials)
        }
    }
    async fn get(
        &self,
        url: &str,
        credentials: &Credentials,
    ) -> Result<reqwest::Response, Failure> {
        self.client
            .get(url)
            .bearer_auth(&credentials.access)
            .header("ChatGPT-Account-Id", &credentials.account_id)
            .header(reqwest::header::ACCEPT, "application/json")
            .header(reqwest::header::CACHE_CONTROL, "no-store")
            .send()
            .await
            .map_err(|_| Failure::new("网络请求失败或超时", 30).kind(ErrorKind::Network))
    }
    async fn quota(&self, credentials: Credentials) -> Result<(Value, Credentials), Failure> {
        let mut credentials = credentials;
        let mut response = self.get(USAGE, &credentials).await?;
        if response.status() == reqwest::StatusCode::UNAUTHORIZED {
            credentials = self.renew(credentials).await?;
            response = self.get(USAGE, &credentials).await?;
        }
        if !response.status().is_success() {
            return Err(Self::rejected(&response));
        }
        Ok((Self::response_json(response).await?, credentials))
    }
    async fn update(
        &self,
        account: &Account,
        mut record: Record,
        force: bool,
        details: bool,
    ) -> Record {
        // Failure cooldown applies even to explicit refresh. Reauthorization
        // clears it through the account-management transaction.
        let credentials = match self.store.credentials(account) {
            Ok(c) => c,
            Err(error) => {
                record.error = Some(error);
                record.retry_at = now() + 60;
                return record;
            }
        };
        if record.identity != credentials.key {
            record = Record {
                identity: credentials.key.clone(),
                ..Record::default()
            };
        }
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        credentials.access.hash(&mut hasher);
        let revision = hasher.finish();
        if record.credential_revision != revision && record.error_kind == ErrorKind::Authentication
        {
            record.retry_at = 0;
            record.error = None;
            record.error_kind = ErrorKind::None;
            record.failures = 0;
        }
        record.credential_revision = revision;
        if record.retry_at > now() {
            return record;
        }
        record.subscription_until = credentials.subscription_until;
        let quota_due = force || record.due() <= now();
        let details_due = details
            && record.details_retry_at <= now()
            && (force || record.details_at + self.store.config.details_ttl_seconds as i64 <= now());
        if !quota_due && !details_due {
            return record;
        }
        let result = async {
            let mut credentials = self.fresh(account).await?;
            if quota_due {
                let (body, fresh) = self.quota(credentials).await?;
                credentials = fresh;
                record
                    .parse_usage(&body)
                    .map_err(|e| Failure::new(&e, 30).kind(ErrorKind::InvalidResponse))?;
                record.subscription_until = credentials.subscription_until;
            }
            if details_due {
                // Re-read after quota's 401 recovery so detail requests never
                // race the token renewal using an old credential snapshot.
                let result = async {
                    let response = self.get(DETAILS, &credentials).await?;
                    if !response.status().is_success() {
                        return Err(Self::rejected(&response));
                    }
                    let body = Self::response_json(response).await?;
                    if body["credits"].as_array().is_none_or(|a| a.len() > 1024) {
                        return Err(Failure::new("重置卡明细响应无效", 60));
                    }
                    record.parse_details(&body);
                    Ok::<(), Failure>(())
                }
                .await;
                if let Err(error) = result {
                    record.details_error = true;
                    record.details_retry_at = error.retry_at;
                }
            }
            Ok::<(), Failure>(())
        }
        .await;
        if let Err(error) = result {
            error.apply(&mut record);
        }
        record
    }
    pub async fn refresh(self: &Arc<Self>, force: bool) {
        let generation = self.forced_generation.load(Ordering::Relaxed);
        let _guard = match self.operation.try_lock() {
            Ok(guard) => guard,
            Err(_) => {
                let guard = self.operation.lock().await;
                if !force || self.forced_generation.load(Ordering::Relaxed) != generation {
                    return;
                }
                guard
            }
        };
        if self.cancellation.is_cancelled() {
            return;
        }
        let accounts = match self.store.accounts() {
            Ok(a) => a,
            Err(e) => {
                self.notice(e);
                return;
            }
        };
        self.publish(true, None);
        let details = self.dialog_visible.load(Ordering::Relaxed);
        let previous = self.records().clone();
        let selected: Vec<Account> = accounts
            .iter()
            .filter(|a| details || a.is_default)
            .cloned()
            .collect();
        let jobs = stream::iter(selected.into_iter().map(|account| {
            let record = previous.get(&account.id).cloned().unwrap_or_default();
            async move {
                let record = self.update(&account, record, force, details).await;
                (account.id, record)
            }
        }))
        .buffer_unordered(self.store.config.max_parallel)
        .collect::<Vec<_>>();
        let updates =
            tokio::select! {_ = self.cancellation.cancelled()=>return,result=jobs=>result};
        let cache = {
            let mut records = self.records();
            records.retain(|id, _| accounts.iter().any(|a| &a.id == id));
            for (id, record) in updates {
                records.insert(id, record);
            }
            json!({"version":1,"accounts":&*records})
        };
        let saved = storage::write_json(&self.store.config.cache_file, &cache);
        if force {
            self.forced_generation.fetch_add(1, Ordering::Relaxed);
        }
        self.publish(
            false,
            saved.err().map(|_| "额度已更新，但缓存保存失败".into()),
        );
    }
    pub async fn run(self: Arc<Self>) {
        loop {
            let visible = self.card_visible.load(Ordering::Relaxed)
                || self.dialog_visible.load(Ordering::Relaxed);
            if visible && self.runtime_allowed.load(Ordering::Relaxed) {
                self.refresh(false).await;
            }
            let delay = if visible {
                self.records()
                    .values()
                    .filter(|r| {
                        self.dialog_visible.load(Ordering::Relaxed)
                            || self
                                .snapshot()
                                .rows
                                .iter()
                                .any(|row| row.is_default && row.record.identity == r.identity)
                    })
                    .map(|r| {
                        let mut due = r.due();
                        if self.dialog_visible.load(Ordering::Relaxed) {
                            due = due.min(
                                (r.details_at + self.store.config.details_ttl_seconds as i64)
                                    .max(r.details_retry_at)
                                    .max(r.retry_at),
                            );
                        }
                        (due - now()).clamp(5, 300) as u64
                    })
                    .min()
                    .unwrap_or(60)
            } else {
                3600
            };
            tokio::select! {_ = self.cancellation.cancelled()=>break,_=self.wake.notified()=>{},_=tokio::time::sleep(Duration::from_secs(delay))=>{}}
        }
    }
    pub async fn stop_daemon(self: &Arc<Self>) {
        let _guard = self.operation.lock().await;
        if self.cancellation.is_cancelled() {
            return;
        }
        self.publish(true, Some("正在停止 Codex 常驻后端…".into()));
        self.notice(
            super::daemon::stop(&self.store.config)
                .await
                .unwrap_or_else(|e| e),
        );
    }
    pub async fn restart_daemon(self: &Arc<Self>) {
        let _guard = self.operation.lock().await;
        if self.cancellation.is_cancelled() {
            return;
        }
        self.publish(true, Some("正在重启 Codex 常驻后端，等待任务结束…".into()));
        self.notice(
            super::daemon::restart(&self.store.config)
                .await
                .unwrap_or_else(|e| e),
        );
    }
    pub async fn switch(self: &Arc<Self>, id: String) {
        {
            let _guard = self.operation.lock().await;
            let retry_at = self.records().get(&id).map(|r| r.retry_at).unwrap_or(0);
            if retry_at > now() {
                self.notice(format!(
                    "未切换：此账号正在冷却，请在 {} 秒后重试",
                    retry_at - now()
                ));
                return;
            }
            self.publish(true, None);
            let preflight = async {
                let accounts = self.store.accounts().map_err(|e| Failure::new(&e, 60))?;
                let account = accounts
                    .iter()
                    .find(|a| a.id == id)
                    .ok_or_else(|| Failure::new("账号已被移除", 60))?;
                let record = self.records().get(&id).cloned().unwrap_or_default();
                // Establish ownership before any failure is cached, including
                // a first-ever preflight receiving HTTP 429.
                let initial = self
                    .store
                    .credentials(account)
                    .map_err(|e| Failure::new(&e, 60))?;
                self.records().entry(id.clone()).or_default().identity = initial.key;
                let credentials = self.fresh(account).await?;
                let (body, credentials) = self.quota(credentials).await?;
                let mut record = record;
                record
                    .parse_usage(&body)
                    .map_err(|e| Failure::new(&e, 60))?;
                record.identity = credentials.key;
                record.subscription_until = credentials.subscription_until;
                self.records().insert(id.clone(), record);
                Ok::<_, Failure>(())
            }
            .await;
            if let Err(error) = preflight {
                let message = format!("未切换：{}", error.message);
                error.apply(self.records().entry(id).or_default());
                self.notice(message);
                return;
            }
            match self.store.switch(&id) {
                Ok(message) => self.notice(message),
                Err(error) => self.notice(error),
            }
        }
        self.refresh(false).await;
    }
    pub async fn rename(self: &Arc<Self>, id: String, label: String) {
        let _guard = self.operation.lock().await;
        match self.store.rename(&id, &label) {
            Ok(()) => self.notice("账号名称已更新".into()),
            Err(error) => self.notice(error),
        }
    }
    fn persist_records(&self) -> Result<(), String> {
        storage::write_json(
            &self.store.config.cache_file,
            &json!({"version":1,"accounts":&*self.records()}),
        )
    }
    pub async fn refresh_reset_details(self: &Arc<Self>, id: String) {
        let _guard = self.operation.lock().await;
        if self.cancellation.is_cancelled() {
            return;
        }
        let retry_at = self
            .records()
            .get(&id)
            .map(|r| r.retry_at.max(r.details_retry_at))
            .unwrap_or(0);
        if retry_at > now() {
            self.notice(format!(
                "重置卡查询冷却中，请在 {} 秒后刷新",
                retry_at - now()
            ));
            return;
        }
        self.publish(true, None);
        let result = async {
            let accounts = self.store.accounts()?;
            let account = accounts.iter().find(|a| a.id == id).ok_or("账号已被移除")?;
            let record = self.records().get(&id).cloned().unwrap_or_default();
            let credentials = self.fresh(account).await.map_err(|e| e.message)?;
            let reply = super::reset::request(&self.store.config, &credentials, None, false)
                .await
                .map_err(|e| e.message)?;
            let mut record = if record.identity == credentials.key {
                record
            } else {
                Record::default()
            };
            record.identity = credentials.key;
            record.subscription_until = credentials.subscription_until;
            record.parse_rpc_limits(&reply.limits.ok_or("未收到重置卡明细")?)?;
            self.records().insert(id.clone(), record);
            self.persist_records()?;
            Ok::<_, String>(())
        }
        .await;
        match result {
            Ok(()) => self.notice("重置卡明细已更新，优先使用最早到期的一张".into()),
            Err(error) => {
                if let Some(record) = self.records().get_mut(&id) {
                    record.details_error = true;
                    record.details_retry_at = record.details_retry_at.max(now() + 30);
                }
                self.notice(error);
            }
        }
    }
    pub async fn consume_reset(self: &Arc<Self>, id: String, requested: super::reset::Attempt) {
        let _guard = self.operation.lock().await;
        if self.cancellation.is_cancelled() {
            return;
        }
        self.publish(true, Some("正在确认并使用重置卡…".into()));
        let result = self.consume_reset_inner(&id, requested).await;
        match result {
            Ok(message) => self.notice(message),
            Err(error) => self.notice(error),
        }
    }
    async fn consume_reset_inner(
        &self,
        id: &str,
        requested: super::reset::Attempt,
    ) -> Result<String, String> {
        // Survives page rebuilding and serializes participating processes. The
        // durable attempt is written before any potentially consuming request.
        let store = self.store.clone();
        let _process_guard = tokio::task::spawn_blocking(move || store.redemption_guard())
            .await
            .map_err(|_| "无法锁定重置操作")??;
        let accounts = self.store.accounts()?;
        let account = accounts
            .iter()
            .find(|a| a.id == id)
            .ok_or("账号已被移除，未使用重置卡")?;
        let credentials = self.store.credentials(account)?;
        if credentials.key != requested.owner {
            return Err("账号身份已变化，请重新确认重置卡".into());
        }
        let previous = super::reset::load(&self.store.config, id)?;
        if previous
            .as_ref()
            .is_some_and(|a| a.owner != requested.owner && a.outcome.is_none())
        {
            return Err("存在其他身份的未确认重置操作，已停止使用卡片".into());
        }
        if let Some(old) = &previous {
            if old.idempotency_key == requested.idempotency_key && old.outcome.is_some() {
                return Ok("该次重置操作已结束，未重复消耗重置卡；可刷新查看额度".into());
            }
            if old.outcome.is_none() && old.idempotency_key != requested.idempotency_key {
                return Err("上次重置结果尚未确认，请先重试上次操作".into());
            }
            if old.retry_at > now() {
                return Err(format!(
                    "请等待 {} 秒后再进行重置操作",
                    old.retry_at - now()
                ));
            }
        }
        let mut record = self.records().get(id).cloned().unwrap_or_default();
        if record.retry_at.max(record.details_retry_at) > now() {
            return Err("账号正在冷却，未使用重置卡，请稍后重试".into());
        }
        let retry = previous.as_ref().is_some_and(|a| a.outcome.is_none());
        let mut attempt = if retry {
            previous.ok_or("重置操作记录不可用")?
        } else {
            requested
        };
        let credentials = self.fresh(account).await.map_err(|e| e.message)?;
        if credentials.key != attempt.owner {
            return Err("授权身份已变化，请重新确认".into());
        }
        super::reset::save(&self.store.config, id, &attempt)?;
        let reply =
            match super::reset::request(&self.store.config, &credentials, Some(&attempt), retry)
                .await
            {
                Ok(reply) => reply,
                Err(error) => {
                    attempt.retry_at = now() + 60;
                    if !retry && !error.submitted {
                        attempt.outcome = Some("notSubmitted".into());
                    }
                    super::reset::save(&self.store.config, id, &attempt)?;
                    if let Some(limits) = error.limits {
                        record.identity = credentials.key.clone();
                        record.subscription_until = credentials.subscription_until;
                        if record.parse_rpc_limits(&limits).is_ok() {
                            self.records().insert(id.into(), record);
                            let _ = self.persist_records();
                        }
                    }
                    return Err(if attempt.outcome.is_none() {
                        format!(
                            "{}；结果未确认，请重试上次操作，不会改用其他卡片",
                            error.message
                        )
                    } else {
                        error.message
                    });
                }
            };
        attempt.outcome = reply.outcome;
        attempt.completed_at = now();
        attempt.retry_at = now() + 60;
        // Retain an unresolved durable intent if this commit fails. A retry
        // still uses its original key and cannot consume a second credit.
        super::reset::save(&self.store.config, id, &attempt)?;
        record.identity = credentials.key;
        record.subscription_until = credentials.subscription_until;
        record.refresh_required = true;
        let rpc_updated = reply
            .limits
            .as_ref()
            .is_some_and(|limits| record.parse_rpc_limits(limits).is_ok());
        if !rpc_updated {
            record = self.update(account, record, true, true).await;
        }
        let updated = !record.refresh_required;
        self.records().insert(id.into(), record);
        let saved = self.persist_records().is_ok();
        let message = match attempt.outcome.as_deref() {
            Some("reset") | Some("alreadyRedeemed") => {
                if updated {
                    "重置成功，额度和重置卡信息已刷新"
                } else {
                    "重置已成功，额度暂未更新，将继续尝试刷新"
                }
            }
            Some("nothingToReset") => "当前没有可重置的额度窗口，未消耗重置卡",
            Some("noCredit") => "所选账号没有可用的重置卡，已重新查询额度",
            _ => "重置结果尚未确认，请刷新后检查",
        };
        Ok(format!(
            "{message}{}",
            if saved {
                ""
            } else {
                "；额度缓存保存失败"
            }
        ))
    }
    pub async fn remove(self: &Arc<Self>, id: String, delete_credentials: bool) {
        let _guard = self.operation.lock().await;
        match self.store.remove(&id, delete_credentials) {
            Ok(()) => {
                self.records().remove(&id);
                let _ = storage::write_json(
                    &self.store.config.cache_file,
                    &json!({"version":1,"accounts":&*self.records()}),
                );
                self.notice(
                    if delete_credentials {
                        "账号已移除并删除托管凭据；系统登录未更改"
                    } else {
                        "账号已从列表移除，原凭据文件保留"
                    }
                    .into(),
                );
            }
            Err(error) => self.notice(error),
        }
    }
    pub fn diagnostics(&self) -> String {
        let snapshot = self.snapshot();
        let mut lines = vec![
            format!("PulseDeck {} / codex-quota", env!("CARGO_PKG_VERSION")),
            format!(
                "账号 {}；存储 {:?}；并发上限 {}",
                snapshot.rows.len(),
                self.store.config.credential_store,
                self.store.config.max_parallel
            ),
            format!(
                "卡片可见 {}；弹窗可见 {}；自动刷新 {}",
                self.card_visible.load(Ordering::Relaxed),
                self.dialog_visible.load(Ordering::Relaxed),
                self.runtime_allowed.load(Ordering::Relaxed)
            ),
        ];
        for (i, row) in snapshot.rows.iter().enumerate() {
            lines.push(format!(
                "账号{}：默认={} 系统={} 数据年龄={}秒 状态={:?} 重试等待={}秒 连续失败={}",
                i + 1,
                row.is_default,
                row.active,
                if row.record.fetched_at == 0 {
                    -1
                } else {
                    (now() - row.record.fetched_at).max(0)
                },
                row.record.error_kind,
                (row.record.retry_at - now()).max(0),
                row.record.failures
            ));
        }
        lines.join("\n")
    }
    pub async fn register(
        self: &Arc<Self>,
        file: std::path::PathBuf,
        replacing: Option<String>,
        cancel: &CancellationToken,
    ) -> Result<String, String> {
        let _guard = self.operation.lock().await;
        if cancel.is_cancelled() {
            return Err("已取消授权".into());
        }
        let key = Credentials::read(&file)?.key;
        let message = self.store.register(&file, replacing.as_deref())?;
        // A new grant clears only its own authentication cooldown, never
        // another account's rate-limit backoff.
        for record in self
            .records()
            .values_mut()
            .filter(|r| r.identity == key && r.error_kind == ErrorKind::Authentication)
        {
            record.retry_at = 0;
            record.error = None;
            record.error_kind = ErrorKind::None;
            record.failures = 0;
        }
        self.publish(false, None);
        Ok(message)
    }
}
