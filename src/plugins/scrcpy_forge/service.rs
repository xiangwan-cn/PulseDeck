//! ScrcpyForge HTTP adapter independent from GTK.
use super::config::{Endpoints, PageConfig};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    hash::{Hash, Hasher},
    io::Read,
    process::{Child, Command, Stdio},
    rc::Rc,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

#[derive(Clone, Debug, Deserialize)]
pub struct Device {
    pub serial: String,
    #[serde(default)]
    pub device_id: String,
    #[serde(default)]
    pub aliases: Vec<String>,
    pub state: String,
    pub model: Option<String>,
    #[serde(default)]
    pub wireless: bool,
}
impl Device {
    pub fn key(&self) -> &str {
        if self.device_id.is_empty() {
            &self.serial
        } else {
            &self.device_id
        }
    }
    pub fn online(&self) -> bool {
        self.state == "device"
    }
    pub fn state_label(&self) -> &'static str {
        match self.state.as_str() {
            "device" => "在线",
            "unauthorized" => "等待手机授权",
            "offline" => "ADB 离线",
            _ => "状态未知",
        }
    }
    fn matches_endpoint(&self, endpoint: &str) -> bool {
        endpoint_equal(&self.serial, endpoint)
            || self.aliases.iter().any(|a| endpoint_equal(a, endpoint))
    }
}
#[derive(Clone, Debug, Deserialize)]
pub struct PairingService {
    pub name: String,
    pub endpoint: String,
}

/// Accept hostname/IPv4 or bracketed IPv6, including an interface scope, and a nonzero port.
pub fn wireless_endpoint_valid(endpoint: &str) -> bool {
    if endpoint.len() > 512
        || endpoint
            .chars()
            .any(|c| c.is_control() || c.is_whitespace())
    {
        return false;
    }
    let Some((host, port)) = endpoint.rsplit_once(':') else {
        return false;
    };
    if port.is_empty()
        || !port.bytes().all(|c| c.is_ascii_digit())
        || port.parse::<u16>().ok().filter(|p| *p != 0).is_none()
    {
        return false;
    }
    if let Some(ip) = host.strip_prefix('[').and_then(|h| h.strip_suffix(']')) {
        let (addr, zone) = ip.split_once('%').map_or((ip, None), |(a, z)| (a, Some(z)));
        addr.parse::<std::net::Ipv6Addr>().is_ok()
            && zone.is_none_or(|z| {
                !z.is_empty()
                    && z.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
            })
    } else {
        !host.is_empty()
            && host.len() <= 253
            && !host.starts_with('-')
            && host
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'-'))
    }
}
fn endpoint_equal(a: &str, b: &str) -> bool {
    a.eq_ignore_ascii_case(b)
        || matches!((a.parse::<std::net::SocketAddr>(),b.parse::<std::net::SocketAddr>()),(Ok(x),Ok(y)) if x==y)
}
fn endpoint_host(endpoint: &str) -> &str {
    endpoint
        .rsplit_once(':')
        .map_or(endpoint, |(host, _)| host)
        .trim_matches(['[', ']'])
}

#[derive(Clone, Debug, Deserialize)]
pub struct ScriptRun {
    pub serial: String,
    #[serde(default)]
    pub device_id: String,
    #[serde(default)]
    pub session_id: String,
    pub name: Option<String>,
    pub running: bool,
    #[serde(default)]
    pub stalled: bool,
    pub error: Option<String>,
}
impl ScriptRun {
    pub fn matches_device(&self, device: &Device) -> bool {
        if self.device_id.is_empty() {
            self.serial == device.serial
        } else {
            self.device_id == device.key()
        }
    }
    pub fn matches_session(&self, session: Option<&SessionState>) -> bool {
        self.session_id.is_empty() || session.is_some_and(|s| s.session_id == self.session_id)
    }
}
#[derive(Clone, Debug, Default, Deserialize)]
pub struct SessionMetrics {
    pub decoded_fps: f64,
    pub preview_fps: f64,
    pub script_fps: f64,
    #[serde(default)]
    pub latest_frame_age_ms: f64,
    pub average_script_ms: f64,
    pub script_p50_ms: f64,
    pub script_p95_ms: f64,
    pub dropped_script_frames: u64,
    pub profile: String,
    pub preview_profile: String,
}
#[derive(Clone, Debug, Deserialize)]
pub struct SessionState {
    pub serial: String,
    #[serde(default)]
    pub device_id: String,
    #[serde(default)]
    pub session_id: String,
    pub profile: String,
    pub preview_profile: String,
    pub preview_mode: String,
}
impl SessionState {
    pub fn key(&self) -> &str {
        if self.device_id.is_empty() {
            &self.serial
        } else {
            &self.device_id
        }
    }
}
fn default_true() -> bool {
    true
}
#[derive(Deserialize)]
struct StateResponse {
    devices: Vec<Device>,
    scripts: Vec<String>,
    runs: Vec<ScriptRun>,
    sessions: Vec<SessionState>,
    #[serde(default = "default_true")]
    script_catalog_available: bool,
    #[serde(default)]
    includes_recent_runs: bool,
}
#[derive(Clone, Debug, Default)]
pub struct Snapshot {
    pub devices: Vec<Device>,
    pub scripts: Vec<String>,
    pub runs: Vec<ScriptRun>,
    pub sessions: Vec<String>,
    pub session_states: HashMap<String, SessionState>,
    pub scripts_available: bool,
    pub runs_available: bool,
    pub sessions_available: bool,
}
impl Snapshot {
    pub fn session(&self, device: &Device) -> Option<&SessionState> {
        self.session_states
            .get(device.key())
            .or_else(|| self.session_states.get(&device.serial))
    }
    pub fn has_session(&self, device: &Device) -> bool {
        self.session(device).is_some() || self.sessions.iter().any(|s| s == &device.serial)
    }
    pub fn partial(&self) -> bool {
        !self.scripts_available || !self.runs_available || !self.sessions_available
    }
}
struct CachedMetadata {
    fetched_at: Instant,
    revision: u64,
    epoch: u64,
    etag: Option<String>,
    value: Snapshot,
}
#[derive(Clone, Debug)]
pub struct PreviewBytes {
    pub hash: u64,
    pub bytes: bytes::Bytes,
    pub age_ms: Option<u64>,
}
#[derive(Clone)]
struct CachedPreview {
    etag: Option<String>,
    frame: PreviewBytes,
    last_used: Instant,
}
#[derive(Default)]
struct PreviewCache {
    entries: HashMap<String, CachedPreview>,
    total_bytes: usize,
}
#[derive(Clone)]
pub struct Client {
    api_url: String,
    endpoints: Endpoints,
    http: reqwest::Client,
    auth: Option<reqwest::header::HeaderValue>,
    metadata_ttl: Duration,
    revision: Arc<AtomicU64>,
    epoch: Arc<AtomicU64>,
    metadata: Arc<tokio::sync::Mutex<Option<CachedMetadata>>>,
    previews: Arc<tokio::sync::Mutex<PreviewCache>>,
}
const MAX_PREVIEW_CACHE_ENTRIES: usize = 32;
const MAX_PREVIEW_CACHE_BYTES: usize = 32 * 1024 * 1024;
const MAX_PREVIEW_BYTES: usize = 8 * 1024 * 1024;
const MAX_METADATA_BYTES: usize = 1024 * 1024;
const MAX_SERVICE_DEVICES: usize = 128;
const MAX_SERVICE_SCRIPTS: usize = 256;
const MAX_SERVICE_RUNS: usize = 512;
const MAX_SERVICE_SESSIONS: usize = 128;
const MAX_SERVICE_TEXT_BYTES: usize = 512;

#[derive(Debug, thiserror::Error)]
enum ServiceError {
    #[error("{endpoint} transport error ({kind})")]
    Transport {
        endpoint: String,
        kind: &'static str,
    },
    #[error("{endpoint} returned HTTP {status}")]
    Status { endpoint: String, status: u16 },
    #[error("{endpoint} response exceeded {limit} bytes")]
    TooLarge { endpoint: String, limit: usize },
    #[error("{endpoint} response decode failed: {detail}")]
    Decode { endpoint: String, detail: String },
    #[error("{endpoint} returned invalid payload: {detail}")]
    InvalidPayload { endpoint: String, detail: String },
}

fn transport_error(endpoint: &str, error: &reqwest::Error) -> anyhow::Error {
    let kind = if error.is_timeout() {
        "timeout"
    } else if error.is_connect() {
        "connect"
    } else {
        "request"
    };
    anyhow::Error::new(ServiceError::Transport {
        endpoint: endpoint.to_owned(),
        kind,
    })
}

fn checked_response(
    response: reqwest::Response,
    endpoint: &str,
) -> anyhow::Result<reqwest::Response> {
    let status = response.status();
    if !status.is_success() {
        return Err(anyhow::Error::new(ServiceError::Status {
            endpoint: endpoint.to_owned(),
            status: status.as_u16(),
        }));
    }
    Ok(response)
}

async fn send_checked(
    request: reqwest::RequestBuilder,
    endpoint: &str,
) -> anyhow::Result<reqwest::Response> {
    let response = request
        .send()
        .await
        .map_err(|error| transport_error(endpoint, &error))?;
    checked_response(response, endpoint)
}

async fn json_limited<T: DeserializeOwned>(
    response: reqwest::Response,
    endpoint: &str,
    limit: usize,
) -> anyhow::Result<T> {
    let bytes = response_bytes_limited(response, endpoint, limit).await?;
    serde_json::from_slice(&bytes).map_err(|error| {
        anyhow::Error::new(ServiceError::Decode {
            endpoint: endpoint.to_owned(),
            detail: error.to_string(),
        })
    })
}

async fn response_bytes_limited(
    mut response: reqwest::Response,
    endpoint: &str,
    limit: usize,
) -> anyhow::Result<bytes::Bytes> {
    let limit = limit.max(1);
    if response
        .content_length()
        .is_some_and(|length| length > limit as u64)
    {
        return Err(anyhow::Error::new(ServiceError::TooLarge {
            endpoint: endpoint.to_owned(),
            limit,
        }));
    }
    let mut bytes = Vec::with_capacity(
        response
            .content_length()
            .map(|length| length as usize)
            .unwrap_or(64 * 1024)
            .min(limit),
    );
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|error| transport_error(endpoint, &error))?
    {
        if bytes.len().saturating_add(chunk.len()) > limit {
            return Err(anyhow::Error::new(ServiceError::TooLarge {
                endpoint: endpoint.to_owned(),
                limit,
            }));
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes::Bytes::from(bytes))
}
impl Client {
    pub fn new(config: &PageConfig) -> anyhow::Result<Self> {
        config.validate().map_err(anyhow::Error::msg)?;
        let token = config.auth_token().map_err(anyhow::Error::msg)?;
        Self::with_token(config, token)
    }
    fn with_token(config: &PageConfig, token: Option<String>) -> anyhow::Result<Self> {
        let auth = token
            .map(|token| {
                let mut value = reqwest::header::HeaderValue::from_str(&format!("Bearer {token}"))?;
                value.set_sensitive(true);
                Ok::<_, reqwest::header::InvalidHeaderValue>(value)
            })
            .transpose()?;
        let mut headers = reqwest::header::HeaderMap::new();
        if let Some(value) = &auth {
            headers.insert(reqwest::header::AUTHORIZATION, value.clone());
        }
        let mut builder = reqwest::Client::builder()
            .timeout(Duration::from_secs(4))
            .connect_timeout(Duration::from_secs(3))
            .redirect(reqwest::redirect::Policy::none())
            .default_headers(headers);
        if config.is_local() {
            builder = builder.no_proxy();
        }
        let http = builder.build()?;
        Ok(Self {
            api_url: config.api_url.trim_end_matches('/').into(),
            endpoints: config.endpoints.clone(),
            http,
            auth,
            metadata_ttl: Duration::from_secs(config.metadata_interval_seconds.max(1)),
            revision: Arc::new(AtomicU64::new(0)),
            epoch: Arc::new(AtomicU64::new(0)),
            metadata: Arc::new(tokio::sync::Mutex::new(None)),
            previews: Default::default(),
        })
    }
    fn url(&self, path: &str) -> String {
        format!("{}/{}", self.api_url, path.trim_start_matches('/'))
    }
    fn endpoint(&self, template: &str, target: &str) -> String {
        template.replace("{serial}", &encode_path_segment(target))
    }
    fn count_request() {
        crate::core::power_debug::increment(crate::core::power_debug::Counter::HttpRequest);
    }
    async fn get_json<T: DeserializeOwned>(&self, path: &str, label: &str) -> anyhow::Result<T> {
        Self::count_request();
        let r = send_checked(self.http.get(self.url(path)), label).await?;
        json_limited(r, label, MAX_METADATA_BYTES).await
    }
    pub async fn healthy(&self) -> bool {
        #[derive(Deserialize)]
        struct Health {
            status: String,
        }
        self.get_json::<Health>(&self.endpoints.health, "health")
            .await
            .is_ok_and(|h| h.status == "ok")
    }
    pub async fn shutdown(&self) -> anyhow::Result<()> {
        let result = send_checked(
            self.http
                .post(self.url(&self.endpoints.shutdown))
                .timeout(Duration::from_secs(3)),
            "shutdown",
        )
        .await
        .map(|_| ());
        self.reset().await;
        result
    }
    pub async fn connect(&self, endpoint: &str) -> anyhow::Result<()> {
        anyhow::ensure!(
            wireless_endpoint_valid(endpoint),
            "请输入有效的设备地址和端口"
        );
        let response = send_checked(
            self.http
                .post(self.url(&self.endpoints.connect))
                .timeout(Duration::from_secs(40))
                .json(&serde_json::json!({"endpoint":endpoint})),
            "connect",
        )
        .await;
        self.invalidate_metadata().await;
        let devices: Vec<Device> = json_limited(response?, "connect", MAX_METADATA_BYTES).await?;
        anyhow::ensure!(
            devices
                .iter()
                .any(|d| d.online() && d.matches_endpoint(endpoint)),
            "后端未确认该设备已连接"
        );
        Ok(())
    }
    pub async fn pairing_services(&self) -> anyhow::Result<Vec<PairingService>> {
        let response = send_checked(
            self.http
                .get(self.url(&self.endpoints.pairing_services))
                .timeout(Duration::from_secs(20)),
            "pairing_services",
        )
        .await?;
        let mut services: Vec<PairingService> =
            json_limited(response, "pairing_services", MAX_METADATA_BYTES).await?;
        anyhow::ensure!(services.len() <= 128, "发现的配对服务过多");
        services.retain(|s| s.name.len() <= 256 && wireless_endpoint_valid(&s.endpoint));
        let mut seen = HashSet::new();
        services.retain(|s| seen.insert(s.endpoint.clone()));
        Ok(services)
    }
    pub async fn pair(&self, endpoint: &str, code: &str) -> anyhow::Result<bool> {
        anyhow::ensure!(
            wireless_endpoint_valid(endpoint),
            "请输入有效的配对地址和端口"
        );
        anyhow::ensure!(
            code.len() == 6 && code.bytes().all(|b| b.is_ascii_digit()),
            "配对码须为六位数字"
        );
        let response = send_checked(
            self.http
                .post(self.url(&self.endpoints.pair))
                .timeout(Duration::from_secs(60))
                .json(&serde_json::json!({"endpoint":endpoint,"code":code})),
            "pair",
        )
        .await;
        self.invalidate_metadata().await;
        let response = response?;
        let confirmed = response
            .headers()
            .get("x-scrcpyforge-connected")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<bool>().ok());
        let devices: Vec<Device> = json_limited(response, "pair", MAX_METADATA_BYTES).await?;
        Ok(confirmed.unwrap_or_else(|| {
            devices.iter().any(|d| {
                d.online()
                    && (d.wireless || !d.aliases.is_empty())
                    && std::iter::once(&d.serial).chain(d.aliases.iter()).any(|a| {
                        wireless_endpoint_valid(a)
                            && endpoint_host(a).eq_ignore_ascii_case(endpoint_host(endpoint))
                    })
            })
        }))
    }
    pub fn revision(&self) -> u64 {
        self.revision.load(Ordering::Acquire)
    }
    pub async fn invalidate_metadata(&self) {
        self.revision.fetch_add(1, Ordering::AcqRel);
    }
    pub async fn reset(&self) {
        self.epoch.fetch_add(1, Ordering::AcqRel);
        self.invalidate_metadata().await;
        *self.metadata.lock().await = None;
        *self.previews.lock().await = PreviewCache::default();
    }
    /// Fast, coherent metadata response. A legacy or partially failed API may
    /// still supply the healthy fields; never make previews wait for metadata.
    pub async fn snapshot(&self) -> anyhow::Result<Snapshot> {
        let revision = self.revision();
        let epoch = self.epoch.load(Ordering::Acquire);
        let mut cache = self.metadata.lock().await;
        if let Some(c) = cache.as_ref().filter(|c| {
            c.epoch == epoch && c.revision == revision && c.fetched_at.elapsed() < self.metadata_ttl
        }) {
            return Ok(c.value.clone());
        }
        let prior = cache.as_ref().filter(|c| c.epoch == epoch);
        let mut request = self.http.get(self.url(&self.endpoints.state));
        if let Some(tag) = prior.and_then(|c| c.etag.as_deref()) {
            request = request.header(reqwest::header::IF_NONE_MATCH, tag);
        }
        Self::count_request();
        let response = request.send().await;
        let primary = async {
            let response = response.map_err(|e| transport_error("state", &e))?;
            if response.status() == reqwest::StatusCode::NOT_MODIFIED {
                let previous = prior
                    .filter(|c| c.etag.is_some())
                    .ok_or_else(|| anyhow::anyhow!("unexpected state 304"))?;
                return Ok::<_, anyhow::Error>((previous.value.clone(), previous.etag.clone()));
            }
            let response = checked_response(response, "state")?;
            let etag = response
                .headers()
                .get(reqwest::header::ETAG)
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned);
            let state: StateResponse = json_limited(response, "state", MAX_METADATA_BYTES).await?;
            let latest_runs = if !state.includes_recent_runs {
                self.get_json::<Vec<ScriptRun>>(&self.endpoints.task_runs, "task_runs")
                    .await
                    .ok()
            } else {
                None
            };
            let sessions = state.sessions.iter().map(|s| s.serial.clone()).collect();
            let mut result = Snapshot {
                devices: state.devices,
                scripts: state.scripts,
                runs: latest_runs.unwrap_or(state.runs),
                sessions,
                session_states: state
                    .sessions
                    .into_iter()
                    .map(|s| (s.key().to_owned(), s))
                    .collect(),
                scripts_available: state.script_catalog_available,
                runs_available: true,
                sessions_available: true,
            };
            normalize_snapshot(&mut result)?;
            // A legacy state ETag does not cover its separate recent-run list.
            Ok((result, etag.filter(|_| state.includes_recent_runs)))
        }
        .await;
        let (value, etag) = match primary {
            Ok(result) => result,
            Err(error) => {
                if service_status(&error) == Some(401) || service_status(&error) == Some(403) {
                    return Err(error);
                }
                let previous = prior.map(|c| c.value.clone()).unwrap_or_default();
                let (devices, scripts, runs, sessions) = tokio::join!(
                    self.get_json::<Vec<Device>>(&self.endpoints.devices, "devices"),
                    self.get_json::<Vec<String>>(&self.endpoints.tasks, "tasks"),
                    self.get_json::<Vec<ScriptRun>>(&self.endpoints.task_runs, "task_runs"),
                    self.get_json::<Vec<String>>(&self.endpoints.sessions, "sessions")
                );
                let scripts_available = scripts.is_ok();
                let runs_available = runs.is_ok();
                let sessions_available = sessions.is_ok();
                let mut snapshot = Snapshot {
                    devices: devices?,
                    scripts: scripts.unwrap_or(previous.scripts),
                    runs: runs.unwrap_or(previous.runs),
                    sessions: sessions.unwrap_or(previous.sessions),
                    // Legacy endpoints cannot assert current mode/profile. Do not reuse stale control state.
                    session_states: HashMap::new(),
                    scripts_available,
                    runs_available,
                    sessions_available,
                };
                normalize_snapshot(&mut snapshot)?;
                (snapshot, None)
            }
        };
        if self.epoch.load(Ordering::Acquire) == epoch {
            *cache = Some(CachedMetadata {
                fetched_at: Instant::now(),
                revision,
                epoch,
                etag,
                value: value.clone(),
            });
        }
        Ok(value)
    }
    pub async fn metrics(&self, devices: &[Device]) -> HashMap<String, SessionMetrics> {
        if devices.is_empty() {
            return HashMap::new();
        }
        let mut result = match self
            .get_json::<HashMap<String, SessionMetrics>>(&self.endpoints.metrics, "metrics")
            .await
        {
            Ok(metrics) => metrics,
            Err(error) if matches!(service_status(&error), Some(404 | 405)) => {
                use futures_util::StreamExt;
                let mut pending = futures_util::stream::iter(devices.iter().cloned())
                    .map(|device| async move {
                        let metrics = self
                            .get_json::<SessionMetrics>(
                                &self.endpoint(&self.endpoints.session_metrics, device.key()),
                                "session_metrics",
                            )
                            .await
                            .ok()?;
                        Some((device.key().to_owned(), metrics))
                    })
                    .buffer_unordered(4);
                let deadline = tokio::time::sleep(Duration::from_secs(4));
                tokio::pin!(deadline);
                let mut metrics = HashMap::new();
                loop {
                    tokio::select! {_=&mut deadline=>break,result=pending.next()=>match result{Some(Some((key,value)))=>{metrics.insert(key,value);},Some(None)=>{},None=>break}}
                }
                metrics
            }
            Err(_) => HashMap::new(),
        };
        result.retain(|serial, m| {
            devices
                .iter()
                .any(|d| d.serial == *serial || d.key() == serial)
                && validate_session_metrics(m).is_ok()
        });
        result
    }
    pub async fn preview(
        &self,
        device: &Device,
        session: Option<&SessionState>,
        has_session: bool,
    ) -> anyhow::Result<PreviewBytes> {
        anyhow::ensure!(device.online(), "device is offline");
        let generation = session.map(|s| s.session_id.as_str()).unwrap_or("");
        let key = format!(
            "{}|{}|{}|{}",
            device.key(),
            device.serial,
            generation,
            has_session
        );
        let epoch = self.epoch.load(Ordering::Acquire);
        let cached = {
            let mut cache = self.previews.lock().await;
            cache.entries.get_mut(&key).map(|entry| {
                entry.last_used = Instant::now();
                entry.clone()
            })
        };
        let (template, label) = if has_session {
            (&self.endpoints.session_preview, "session_preview")
        } else {
            (&self.endpoints.device_preview, "device_preview")
        };
        let mut request = self
            .http
            .get(self.url(&self.endpoint(template, device.key())));
        if let Some(etag) = cached.as_ref().and_then(|v| v.etag.as_deref()) {
            request = request.header(reqwest::header::IF_NONE_MATCH, etag);
        }
        Self::count_request();
        let response = request
            .send()
            .await
            .map_err(|e| transport_error(label, &e))?;
        let age = response
            .headers()
            .get("x-scrcpyforge-frame-age-ms")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse().ok());
        if response.status() == reqwest::StatusCode::NOT_MODIFIED {
            let mut frame = cached
                .ok_or_else(|| anyhow::anyhow!("unexpected preview 304"))?
                .frame;
            frame.age_ms = age;
            return Ok(frame);
        }
        let response = checked_response(response, label)?;
        let etag = response
            .headers()
            .get(reqwest::header::ETAG)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        let bytes = response_bytes_limited(response, label, MAX_PREVIEW_BYTES).await?;
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        bytes.hash(&mut hasher);
        let frame = PreviewBytes {
            hash: hasher.finish(),
            bytes,
            age_ms: age,
        };
        let mut cache = self.previews.lock().await;
        if self.epoch.load(Ordering::Acquire) == epoch {
            if let Some(old) = cache.entries.insert(
                key,
                CachedPreview {
                    etag,
                    frame: frame.clone(),
                    last_used: Instant::now(),
                },
            ) {
                cache.total_bytes = cache.total_bytes.saturating_sub(old.frame.bytes.len());
            }
            cache.total_bytes = cache.total_bytes.saturating_add(frame.bytes.len());
            while cache.entries.len() > MAX_PREVIEW_CACHE_ENTRIES
                || cache.total_bytes > MAX_PREVIEW_CACHE_BYTES
            {
                let Some(key) = cache
                    .entries
                    .iter()
                    .min_by_key(|(_, v)| v.last_used)
                    .map(|(k, _)| k.clone())
                else {
                    break;
                };
                if let Some(entry) = cache.entries.remove(&key) {
                    cache.total_bytes = cache.total_bytes.saturating_sub(entry.frame.bytes.len());
                }
            }
        }
        Ok(frame)
    }
    async fn mutate(&self, request: reqwest::RequestBuilder, label: &str) -> anyhow::Result<()> {
        let result = send_checked(request, label).await.map(|_| ());
        self.invalidate_metadata().await;
        result
    }
    pub async fn start_session(&self, target: &str) -> anyhow::Result<()> {
        self.mutate(
            self.http
                .post(self.url(&self.endpoint(&self.endpoints.session_start, target)))
                .timeout(Duration::from_secs(40))
                .json(&serde_json::json!({})),
            "session_start",
        )
        .await
    }
    pub async fn run_script(&self, target: &str, name: &str) -> anyhow::Result<()> {
        self.mutate(
            self.http
                .post(self.url(&self.endpoints.task_run))
                .timeout(Duration::from_secs(15))
                .json(&RunNamed {
                    serial: target,
                    name,
                }),
            "task_run",
        )
        .await
    }
    pub async fn stop_script(&self, target: &str) -> anyhow::Result<()> {
        self.mutate(
            self.http
                .post(self.url(&self.endpoint(&self.endpoints.task_stop, target))),
            "task_stop",
        )
        .await
    }
    fn websocket_request(
        &self,
        path: &str,
    ) -> anyhow::Result<tokio_tungstenite::tungstenite::http::Request<()>> {
        let mut url = reqwest::Url::parse(&self.url(path))?;
        let scheme = if url.scheme() == "https" { "wss" } else { "ws" };
        url.set_scheme(scheme)
            .map_err(|_| anyhow::anyhow!("invalid WebSocket URL"))?;
        let mut request = url.as_str().into_client_request()?;
        if let Some(auth) = &self.auth {
            request
                .headers_mut()
                .insert(reqwest::header::AUTHORIZATION, auth.clone());
        }
        Ok(request)
    }
    pub fn preview_stream_request(
        &self,
        target: &str,
    ) -> anyhow::Result<tokio_tungstenite::tungstenite::http::Request<()>> {
        self.websocket_request(&self.endpoint(&self.endpoints.preview_stream, target))
    }
    pub fn events_request(
        &self,
    ) -> anyhow::Result<tokio_tungstenite::tungstenite::http::Request<()>> {
        self.websocket_request(&self.endpoints.events)
    }
    pub async fn set_preview_mode(&self, target: &str, mode: &str) -> anyhow::Result<()> {
        self.mutate(
            self.http
                .post(self.url(&self.endpoint(&self.endpoints.preview_mode, target)))
                .json(&serde_json::json!({"mode":mode})),
            "preview_mode",
        )
        .await
    }
    pub async fn set_script_profile(&self, target: &str, profile: &str) -> anyhow::Result<()> {
        self.set_profile(target, "script-profile", profile).await
    }
    pub async fn set_preview_profile(&self, target: &str, profile: &str) -> anyhow::Result<()> {
        self.set_profile(target, "preview-profile", profile).await
    }
    async fn set_profile(&self, target: &str, kind: &str, profile: &str) -> anyhow::Result<()> {
        let path = self
            .endpoint(&self.endpoints.profile, target)
            .replace("{kind}", kind);
        self.mutate(
            self.http
                .post(self.url(&path))
                .json(&serde_json::json!({"profile":profile})),
            kind,
        )
        .await
    }
}
fn service_status(error: &anyhow::Error) -> Option<u16> {
    error.downcast_ref::<ServiceError>().and_then(|e| {
        if let ServiceError::Status { status, .. } = e {
            Some(*status)
        } else {
            None
        }
    })
}
fn valid_target(value: &str) -> bool {
    !value.trim().is_empty()
        && value.len() <= MAX_SERVICE_TEXT_BYTES
        && !matches!(value, "." | "..")
        && !value.chars().any(char::is_control)
}
fn normalize_snapshot(snapshot: &mut Snapshot) -> anyhow::Result<()> {
    anyhow::ensure!(
        snapshot.devices.len() <= MAX_SERVICE_DEVICES,
        "SF device list exceeds supported collection limit"
    );
    // A bad optional catalogue must not remove healthy device cards. Keep a
    // bounded read-only projection and disable controls dependent on it.
    if snapshot.scripts.len() > MAX_SERVICE_SCRIPTS {
        snapshot.scripts.truncate(MAX_SERVICE_SCRIPTS);
        snapshot.scripts_available = false;
    }
    if snapshot.runs.len() > MAX_SERVICE_RUNS {
        snapshot.runs.truncate(MAX_SERVICE_RUNS);
        snapshot.runs_available = false;
    }
    if snapshot.sessions.len() > MAX_SERVICE_SESSIONS
        || snapshot.session_states.len() > MAX_SERVICE_SESSIONS
    {
        snapshot.sessions.truncate(MAX_SERVICE_SESSIONS);
        snapshot.session_states.clear();
        snapshot.sessions_available = false;
    }
    for d in &snapshot.devices {
        anyhow::ensure!(
            valid_target(&d.serial)
                && valid_target(d.key())
                && d.aliases.len() <= 64
                && d.aliases.iter().all(|a| valid_target(a)),
            "invalid device identity"
        );
    }
    // The backend selects the physical identity. Defend against duplicated
    // records without ever assuming two phones of the same model are one.
    snapshot.devices.sort_by(|a, b| {
        a.key()
            .cmp(b.key())
            .then_with(|| b.online().cmp(&a.online()))
            .then_with(|| a.serial.cmp(&b.serial))
    });
    snapshot.devices.dedup_by(|a, b| a.key() == b.key());
    snapshot.scripts.retain(|s| valid_target(s));
    snapshot.scripts.sort();
    snapshot.scripts.dedup();
    snapshot.sessions.retain(|s| valid_target(s));
    snapshot.sessions.sort();
    snapshot.sessions.dedup();
    snapshot.runs.retain(|r| {
        valid_target(&r.serial)
            && r.device_id.len() <= MAX_SERVICE_TEXT_BYTES
            && r.session_id.len() <= MAX_SERVICE_TEXT_BYTES
    });
    snapshot.runs.sort_by(|a, b| {
        b.running
            .cmp(&a.running)
            .then_with(|| a.serial.cmp(&b.serial))
    });
    snapshot.session_states.retain(|_, s| {
        valid_target(&s.serial)
            && valid_target(s.key())
            && s.session_id.len() <= MAX_SERVICE_TEXT_BYTES
            && s.profile.len() <= 64
            && s.preview_profile.len() <= 64
            && s.preview_mode.len() <= 64
    });
    for d in &mut snapshot.devices {
        if let Some(model) = &mut d.model {
            *model = model.chars().take(128).collect();
        }
    }
    for r in &mut snapshot.runs {
        if let Some(error) = &mut r.error {
            *error = error.chars().take(512).collect();
        }
        if let Some(name) = &mut r.name {
            *name = name.chars().take(128).collect();
        }
    }
    Ok(())
}

fn validate_session_metrics(metrics: &SessionMetrics) -> anyhow::Result<()> {
    let values = [
        metrics.decoded_fps,
        metrics.preview_fps,
        metrics.script_fps,
        metrics.latest_frame_age_ms,
        metrics.average_script_ms,
        metrics.script_p50_ms,
        metrics.script_p95_ms,
    ];
    if values.iter().any(|value| !value.is_finite())
        || metrics.profile.len() > MAX_SERVICE_TEXT_BYTES
        || metrics.preview_profile.len() > MAX_SERVICE_TEXT_BYTES
    {
        return Err(anyhow::Error::new(ServiceError::InvalidPayload {
            endpoint: "session_metrics".into(),
            detail: "metrics contain a non-finite value or oversized profile".into(),
        }));
    }
    Ok(())
}

fn encode_path_segment(value: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut encoded = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            encoded.push(byte as char);
        } else {
            encoded.push('%');
            encoded.push(HEX[(byte >> 4) as usize] as char);
            encoded.push(HEX[(byte & 0x0f) as usize] as char);
        }
    }
    encoded
}

#[derive(Serialize)]
struct RunNamed<'a> {
    serial: &'a str,
    name: &'a str,
}

#[derive(Clone, Default)]
pub struct DaemonController {
    child: Rc<RefCell<Option<Child>>>,
    program: Rc<RefCell<Option<String>>>,
}

const MAX_DAEMON_STDERR_TAIL_BYTES: usize = 64 * 1024;

impl DaemonController {
    pub fn start(
        &self,
        program: &str,
        args: &[String],
        token: Option<&str>,
    ) -> std::io::Result<()> {
        if self.running() {
            return Ok(());
        }
        let mut command = Command::new(program);
        if let Some(token) = token {
            command.env("SCRCPYFORGE_AUTH_TOKEN", token);
        } else {
            command.env_remove("SCRCPYFORGE_AUTH_TOKEN");
        }
        command
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            command.process_group(0);
        }
        let mut child = command.spawn()?;
        if let Some(stderr) = child.stderr.take() {
            let program_name = program.to_owned();
            let _ = std::thread::Builder::new()
                .name("pulsedeck-daemon-stderr".into())
                .spawn(move || drain_daemon_stderr(stderr, &program_name));
        }
        *self.program.borrow_mut() = Some(program.to_owned());
        *self.child.borrow_mut() = Some(child);
        Ok(())
    }
    pub fn stop(&self) {
        if let Some(child) = self.take() {
            // Process reaping and the grace period must not block the GTK
            // main loop. The caller can use `take` when it needs to sequence
            // the service API shutdown before this worker.
            let _ = std::thread::Builder::new()
                .name("pulsedeck-daemon-stop".into())
                .spawn(|| stop_child_blocking(child));
        }
    }

    pub fn take(&self) -> Option<Child> {
        self.program.borrow_mut().take();
        self.child.borrow_mut().take()
    }
    pub fn running(&self) -> bool {
        let mut slot = self.child.borrow_mut();
        if let Some(child) = slot.as_mut() {
            match child.try_wait() {
                Ok(None) => true,
                Ok(Some(status)) => {
                    let program = self
                        .program
                        .borrow_mut()
                        .take()
                        .unwrap_or_else(|| "forge-daemon".into());
                    tracing::warn!(
                        program = %program,
                        exit_code = ?status.code(),
                        "ScrcpyForge daemon exited before/while becoming healthy"
                    );
                    *slot = None;
                    false
                }
                Err(error) => {
                    tracing::warn!(%error, "failed to inspect ScrcpyForge daemon status");
                    true
                }
            }
        } else {
            false
        }
    }
}

pub(super) fn stop_child_blocking(mut child: Child) {
    #[cfg(unix)]
    {
        // A caller normally attempted the HTTP shutdown first. Give a
        // cooperative daemon a short window to exit before sending a signal;
        // this also keeps the common path free of unnecessary process-group
        // termination.
        if wait_for_child_exit(&mut child, Duration::from_millis(500)) {
            return;
        }
        let process_group = -(child.id() as libc::pid_t);
        unsafe {
            let _ = libc::kill(process_group, libc::SIGTERM);
        }
        if wait_for_child_exit(&mut child, Duration::from_secs(2)) {
            return;
        }
        unsafe {
            let _ = libc::kill(process_group, libc::SIGKILL);
        }
        let _ = child.kill();
        let _ = child.wait();
    }
    #[cfg(not(unix))]
    {
        let _ = child.kill();
        let _ = child.wait();
    }
}

#[cfg(unix)]
fn wait_for_child_exit(child: &mut Child, grace: Duration) -> bool {
    let deadline = std::time::Instant::now()
        .checked_add(grace)
        .unwrap_or_else(std::time::Instant::now);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return true,
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(25));
            }
            _ => return false,
        }
    }
}
impl Drop for DaemonController {
    fn drop(&mut self) {
        if Rc::strong_count(&self.child) == 1 {
            self.stop()
        }
    }
}

fn drain_daemon_stderr(mut stderr: impl Read, program: &str) {
    let mut tail = std::collections::VecDeque::with_capacity(MAX_DAEMON_STDERR_TAIL_BYTES);
    let mut buffer = [0_u8; 4096];
    loop {
        match stderr.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => {
                for byte in &buffer[..read] {
                    if tail.len() == MAX_DAEMON_STDERR_TAIL_BYTES {
                        tail.pop_front();
                    }
                    tail.push_back(*byte);
                }
            }
            Err(error) => {
                tracing::debug!(%error, program, "failed to drain ScrcpyForge daemon stderr");
                break;
            }
        }
    }
    if tail.is_empty() {
        return;
    }
    let bytes = tail.into_iter().collect::<Vec<_>>();
    let message = String::from_utf8_lossy(&bytes);
    let message = message.trim();
    if !message.is_empty() {
        tracing::warn!(program, stderr_tail = %message, "ScrcpyForge daemon stderr");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    type Requests = Arc<std::sync::Mutex<Vec<(String, bool)>>>;
    async fn mock(partial: bool) -> (Client, Requests, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let seen: Requests = Default::default();
        let records = seen.clone();
        let task = tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let records = records.clone();
                tokio::spawn(async move {
                    let mut request = Vec::new();
                    let mut chunk = [0u8; 2048];
                    loop {
                        let count = socket.read(&mut chunk).await.unwrap();
                        if count == 0 {
                            return;
                        }
                        request.extend_from_slice(&chunk[..count]);
                        if let Some(end) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                            let headers = String::from_utf8_lossy(&request[..end]);
                            let len = headers
                                .lines()
                                .find_map(|l| {
                                    l.to_ascii_lowercase()
                                        .strip_prefix("content-length:")
                                        .and_then(|v| v.trim().parse::<usize>().ok())
                                })
                                .unwrap_or(0);
                            if request.len() >= end + 4 + len {
                                break;
                            }
                        }
                    }
                    let request = String::from_utf8_lossy(&request);
                    let path = request.split_whitespace().nth(1).unwrap();
                    let conditional = request.to_ascii_lowercase().contains("if-none-match:");
                    records
                        .lock()
                        .unwrap()
                        .push((path.to_string(), conditional));
                    let devices = r#"[{"serial":"phone","device_id":"physical-a","state":"device","model":"Same"}]"#;
                    let state = format!(
                        r#"{{"devices":{devices},"scripts":["example_script"],"runs":[],"sessions":[{{"serial":"phone","device_id":"physical-a","session_id":"session-1","profile":"auto","preview_profile":"eco","preview_mode":"five_seconds"}}],"includes_recent_runs":true}}"#
                    );
                    let (status,body,extra)=match path{
                        "/api/v1/state" if partial=>("503 Service Unavailable",String::new(),""),
                        "/api/v1/state" if conditional=>("304 Not Modified",String::new(),"ETag: \"state\"\r\n"),
                        "/api/v1/state"=>("200 OK",state,"ETag: \"state\"\r\n"),
                        "/api/v1/devices"=>("200 OK",devices.to_owned(),""),
                        "/api/v1/scripts" if partial=>("503 Service Unavailable",String::new(),""),
                        "/api/v1/devices/connect"=>("200 OK","[]".into(),""),
                        "/api/v1/devices/pair"=>("200 OK",r#"[{"serial":"adb-phone._adb-tls-connect._tcp","state":"device","wireless":true}]"#.into(),"x-scrcpyforge-connected: true\r\n"),
                        "/api/v1/sessions/physical-a/frame.jpg" if conditional=>("304 Not Modified",String::new(),"ETag: \"frame\"\r\n"),
                        "/api/v1/sessions/physical-a/frame.jpg"=>("200 OK","frame bytes".into(),"ETag: \"frame\"\r\n"),
                        _=>("200 OK","[]".into(),""),
                    };
                    let response=format!("HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\nContent-Type: application/json\r\n{extra}\r\n{body}",body.len());
                    let _ = socket.write_all(response.as_bytes()).await;
                });
            }
        });
        let config = PageConfig {
            api_url: format!("http://{address}/api/v1"),
            ..Default::default()
        };
        (Client::new(&config).unwrap(), seen, task)
    }
    #[tokio::test]
    async fn http_and_websocket_share_auth_without_url_credentials() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let token = "fixture-token-for-sf";
        let config = PageConfig {
            api_url: format!("http://{address}/api/v1"),
            ..Default::default()
        };
        let client = Client::with_token(&config, Some(token.into())).unwrap();
        let task = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            let mut buffer = [0; 2048];
            while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                let n = socket.read(&mut buffer).await.unwrap();
                if n == 0 {
                    break;
                }
                request.extend_from_slice(&buffer[..n]);
            }
            let request = String::from_utf8(request).unwrap();
            assert!(request.lines().any(|line| line
                .to_ascii_lowercase()
                .starts_with("authorization: bearer fixture-token-for-sf")));
            let body = r#"{"status":"ok"}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            socket.write_all(response.as_bytes()).await.unwrap();
        });
        assert!(client.healthy().await);
        task.await.unwrap();
        let request = client.events_request().unwrap();
        assert_eq!(
            request.headers()[reqwest::header::AUTHORIZATION],
            format!("Bearer {token}")
        );
        assert!(!request.uri().to_string().contains(token));
        assert!(request.headers()[reqwest::header::AUTHORIZATION].is_sensitive());
    }
    #[tokio::test]
    async fn aggregated_metadata_and_etag_replace_five_requests() {
        let (client, seen, task) = mock(false).await;
        let snapshot = client.snapshot().await.unwrap();
        assert_eq!(snapshot.devices.len(), 1);
        assert_eq!(
            snapshot.session(&snapshot.devices[0]).unwrap().session_id,
            "session-1"
        );
        assert_eq!(
            seen.lock().unwrap().as_slice(),
            &[("/api/v1/state".into(), false)]
        );
        client.invalidate_metadata().await;
        assert_eq!(client.snapshot().await.unwrap().devices.len(), 1);
        assert_eq!(seen.lock().unwrap().len(), 2);
        assert!(seen.lock().unwrap()[1].1);
        task.abort();
    }
    #[tokio::test]
    async fn partial_script_failure_does_not_hide_devices_or_enable_stale_controls() {
        let (client, _, task) = mock(true).await;
        let snapshot = client.snapshot().await.unwrap();
        assert_eq!(snapshot.devices.len(), 1);
        assert!(!snapshot.scripts_available);
        assert!(snapshot.runs_available);
        assert!(snapshot.partial());
        task.abort();
    }
    #[tokio::test]
    async fn connect_requires_online_target_and_pair_uses_verified_result() {
        let (client, _, task) = mock(false).await;
        assert!(client.connect("phone.example:5555").await.is_err());
        assert!(client.pair("phone.example:37123", "123456").await.unwrap());
        task.abort();
    }
    #[tokio::test]
    async fn conditional_preview_reuses_content_and_reset_drops_validators() {
        let (client, seen, task) = mock(false).await;
        let snapshot = client.snapshot().await.unwrap();
        let device = &snapshot.devices[0];
        let session = snapshot.session(device);
        let first = client.preview(device, session, true).await.unwrap();
        let second = client.preview(device, session, true).await.unwrap();
        assert_eq!(first.hash, second.hash);
        assert_eq!(first.bytes.as_ptr(), second.bytes.as_ptr());
        assert!(seen.lock().unwrap().last().unwrap().1);
        client.reset().await;
        client.preview(device, session, true).await.unwrap();
        assert!(!seen.lock().unwrap().last().unwrap().1);
        task.abort();
    }
    #[test]
    fn stable_identity_dedup_does_not_merge_two_equal_models() {
        let mut snapshot = Snapshot { devices: serde_json::from_str(r#"[{"serial":"a","device_id":"id-a","state":"offline","model":"Same"},{"serial":"a-wifi","device_id":"id-a","state":"device","model":"Same"},{"serial":"b","device_id":"id-b","state":"device","model":"Same"}]"#).unwrap(), ..Default::default() };
        normalize_snapshot(&mut snapshot).unwrap();
        assert_eq!(snapshot.devices.len(), 2);
        assert_eq!(snapshot.devices[0].serial, "a-wifi");
    }
}
