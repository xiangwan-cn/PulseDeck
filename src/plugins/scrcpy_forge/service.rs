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
    pub device_id: String,
    pub aliases: Vec<String>,
    pub state: String,
    pub model: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
pub struct ExcludedTransports {
    pub offline: usize,
    pub unauthorized: usize,
    pub unsupported: usize,
    pub checking: usize,
    pub unknown: usize,
}
impl ExcludedTransports {
    pub fn summary(self, available: usize) -> String {
        let mut text = format!("可用设备：{available} 台");
        let other = [
            ("待授权", self.unauthorized),
            ("离线", self.offline),
            ("不支持", self.unsupported),
            ("检查中", self.checking),
            ("状态未知", self.unknown),
        ]
        .into_iter()
        .filter(|(_, count)| *count != 0)
        .map(|(label, count)| format!("{label} {count}"))
        .collect::<Vec<_>>();
        if !other.is_empty() {
            text.push_str("\n其他 ADB 连接：");
            text.push_str(&other.join(" · "));
        }
        text
    }
}
impl Device {
    pub fn key(&self) -> &str {
        &self.device_id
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
#[derive(Clone, Debug, Deserialize)]
pub struct ScriptRun {
    pub serial: String,
    pub device_id: String,
    pub session_id: String,
    pub name: Option<String>,
    pub running: bool,
    pub stalled: bool,
    pub error: Option<String>,
}
impl ScriptRun {
    pub fn matches_device(&self, device: &Device) -> bool {
        self.device_id == device.key()
    }
    pub fn matches_session(&self, session: Option<&SessionState>) -> bool {
        session.is_some_and(|s| s.session_id == self.session_id)
    }
}
#[derive(Clone, Debug, Default, Deserialize)]
pub struct SessionMetrics {
    pub decoded_fps: f64,
    pub preview_fps: f64,
    pub script_fps: f64,
    pub latest_frame_age_ms: f64,
    pub average_script_ms: f64,
    pub script_p50_ms: f64,
    pub script_p95_ms: f64,
    pub dropped_script_frames: u64,
    pub script_rescans: u64,
    pub preview_profile: String,
}
#[derive(Clone, Debug, Deserialize)]
pub struct CaptureState {
    pub profile: String,
    pub short_edge: Option<u32>,
    pub max_size: u32,
    pub script_size_override: bool,
    pub max_fps: u32,
    pub bit_rate: u32,
}
impl CaptureState {
    pub fn size_label(&self) -> String {
        let size = if let Some(size) = self.short_edge {
            format!("短边 {size}P")
        } else if self.max_size == 0 {
            "原机分辨率".into()
        } else {
            format!("最长边 {}", self.max_size)
        };
        if self.script_size_override {
            format!("脚本指定 · {size}")
        } else {
            size
        }
    }
    fn valid(&self) -> bool {
        matches!(self.profile.as_str(), "eco" | "balanced" | "realtime")
            && self.short_edge.is_none_or(|v| (240..=8192).contains(&v))
            && (self.max_size == 0 || (240..=8192).contains(&self.max_size))
            && (1..=120).contains(&self.max_fps)
            && (100_000..=50_000_000).contains(&self.bit_rate)
    }
}
#[derive(Clone, Debug, Deserialize)]
pub struct SessionState {
    pub serial: String,
    pub device_id: String,
    pub session_id: String,
    pub capture: CaptureState,
    pub script_active: bool,
    pub preview_profile: String,
    pub preview_mode: String,
}
impl SessionState {
    pub fn key(&self) -> &str {
        &self.device_id
    }
}
#[derive(Deserialize)]
struct StateResponse {
    devices: Vec<Device>,
    excluded_transports: ExcludedTransports,
    scripts: Vec<String>,
    runs: Vec<ScriptRun>,
    sessions: Vec<SessionState>,
    script_catalog_available: bool,
}
#[derive(Deserialize)]
struct PairResponse {
    devices: Vec<Device>,
    connected: bool,
}
#[derive(Clone, Debug, Default)]
pub struct Snapshot {
    pub devices: Vec<Device>,
    pub excluded_transports: ExcludedTransports,
    pub scripts: Vec<String>,
    pub runs: Vec<ScriptRun>,
    pub session_states: HashMap<String, SessionState>,
    pub scripts_available: bool,
    pub runs_available: bool,
    pub sessions_available: bool,
}
impl Snapshot {
    pub fn session(&self, device: &Device) -> Option<&SessionState> {
        self.session_states.get(device.key())
    }
    pub fn has_session(&self, device: &Device) -> bool {
        self.session(device).is_some()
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
#[derive(Clone, Debug)]
pub struct HealthInfo {
    pub web_url: Option<String>,
}

fn validated_web_url(value: &str) -> Option<String> {
    if value.len() > 2048 {
        return None;
    }
    let url = reqwest::Url::parse(value).ok()?;
    (matches!(url.scheme(), "http" | "https")
        && url.host_str().is_some()
        && url.username().is_empty()
        && url.password().is_none()
        && url.query().is_none()
        && url.fragment().is_none()
        && url.path() == "/")
        .then(|| url.to_string())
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
    pub async fn health_info(&self) -> Option<HealthInfo> {
        #[derive(Deserialize)]
        struct Health {
            status: String,
            web_url: String,
        }
        let health = self
            .get_json::<Health>(&self.endpoints.health, "health")
            .await
            .ok()?;
        if health.status != "ok" {
            return None;
        }
        Some(HealthInfo {
            web_url: validated_web_url(&health.web_url),
        })
    }
    pub async fn healthy(&self) -> bool {
        self.health_info().await.is_some()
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
        let paired: PairResponse = json_limited(response?, "pair", MAX_METADATA_BYTES).await?;
        anyhow::ensure!(
            paired.devices.len() <= MAX_SERVICE_DEVICES,
            "SF device list exceeds supported collection limit"
        );
        Ok(paired.connected)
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
    /// The v2 aggregate state is the sole source of metadata. It can report
    /// catalogue health independently; never mix different API snapshots.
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
            let mut result = Snapshot {
                devices: state.devices,
                excluded_transports: state.excluded_transports,
                scripts: state.scripts,
                runs: state.runs,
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
            Ok((result, etag))
        }
        .await;
        let (value, etag) = primary?;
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
        let mut result = self
            .get_json::<HashMap<String, SessionMetrics>>(&self.endpoints.metrics, "metrics")
            .await
            .unwrap_or_default();
        result.retain(|serial, m| {
            devices.iter().any(|d| d.key() == serial) && validate_session_metrics(m).is_ok()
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
    pub async fn run_script(&self, target: &str, name: &str) -> anyhow::Result<()> {
        self.mutate(
            self.http
                .post(self.url(&self.endpoints.task_run))
                .timeout(Duration::from_secs(60))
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
    pub async fn set_capture_profile(&self, target: &str, profile: &str) -> anyhow::Result<()> {
        let path = self.endpoint(&self.endpoints.capture_profile, target);
        self.mutate(
            self.http
                .post(self.url(&path))
                .timeout(Duration::from_secs(45))
                .json(&serde_json::json!({"profile":profile})),
            "capture-profile",
        )
        .await
    }
    pub async fn set_preview_profile(&self, target: &str, profile: &str) -> anyhow::Result<()> {
        self.set_profile(
            target,
            &self.endpoints.preview_profile,
            "preview-profile",
            profile,
        )
        .await
    }
    async fn set_profile(
        &self,
        target: &str,
        endpoint: &str,
        kind: &str,
        profile: &str,
    ) -> anyhow::Result<()> {
        let path = self.endpoint(endpoint, target);
        self.mutate(
            self.http
                .post(self.url(&path))
                .json(&serde_json::json!({"profile":profile})),
            kind,
        )
        .await
    }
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
    if snapshot.session_states.len() > MAX_SERVICE_SESSIONS {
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
    // SF publishes only confirmed online capture devices. Defensively keep
    // an unexpected unavailable transport out of card/preview projections.
    snapshot.devices.retain(Device::online);
    snapshot.scripts.retain(|s| valid_target(s));
    snapshot.scripts.sort();
    snapshot.scripts.dedup();
    let runs_count = snapshot.runs.len();
    snapshot.runs.retain(|r| {
        valid_target(&r.serial) && valid_target(&r.device_id) && valid_target(&r.session_id)
    });
    snapshot.runs_available &= snapshot.runs.len() == runs_count;
    snapshot.runs.sort_by(|a, b| {
        b.running
            .cmp(&a.running)
            .then_with(|| a.serial.cmp(&b.serial))
    });
    let sessions_count = snapshot.session_states.len();
    snapshot.session_states.retain(|_, s| {
        valid_target(&s.serial)
            && valid_target(s.key())
            && valid_target(&s.session_id)
            && s.capture.valid()
            && s.preview_profile.len() <= 64
            && s.preview_mode.len() <= 64
    });
    snapshot.sessions_available &= snapshot.session_states.len() == sessions_count;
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
    async fn mock(
        partial: bool,
        unavailable: bool,
    ) -> (Client, Requests, tokio::task::JoinHandle<()>) {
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
                    let devices = r#"[{"serial":"phone","device_id":"physical-a","aliases":[],"state":"device","model":"Same","wireless":false}]"#;
                    let state = format!(
                        r#"{{"devices":{devices},"excluded_transports":{{"offline":1,"unauthorized":0,"unsupported":1,"checking":0,"unknown":0}},"scripts":["example_script"],"runs":[],"sessions":[{{"serial":"phone","device_id":"physical-a","session_id":"session-1","capture":{{"profile":"balanced","short_edge":960,"max_size":1706,"script_size_override":false,"max_fps":30,"bit_rate":4000000}},"script_active":false,"preview_profile":"eco","preview_mode":"five_seconds"}}],"script_catalog_available":{}}}"#,
                        !partial
                    );
                    let (status,body,extra)=match path{
                        "/api/v2/state" if unavailable=>("503 Service Unavailable",String::new(),""),
                        "/api/v2/state" if conditional=>("304 Not Modified",String::new(),"ETag: \"state\"\r\n"),
                        "/api/v2/state"=>("200 OK",state,"ETag: \"state\"\r\n"),
                        "/api/v2/devices/connect"=>("200 OK","[]".into(),""),
                        "/api/v2/devices/pair"=>("200 OK",r#"{"devices":[{"serial":"adb-phone._adb-tls-connect._tcp","device_id":"physical-a","aliases":[],"state":"device","wireless":true}],"connected":true}"#.into(),""),
                        "/api/v2/sessions/physical-a/frame.jpg" if conditional=>("304 Not Modified",String::new(),"ETag: \"frame\"\r\n"),
                        "/api/v2/sessions/physical-a/frame.jpg"=>("200 OK","frame bytes".into(),"ETag: \"frame\"\r\n"),
                        _=>("200 OK","[]".into(),""),
                    };
                    let response=format!("HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\nContent-Type: application/json\r\n{extra}\r\n{body}",body.len());
                    let _ = socket.write_all(response.as_bytes()).await;
                });
            }
        });
        let config = PageConfig {
            api_url: format!("http://{address}/api/v2"),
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
            api_url: format!("http://{address}/api/v2"),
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
            let body = r#"{"status":"ok","web_url":"http://workstation.local:27180/"}"#;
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
        let (client, seen, task) = mock(false, false).await;
        let snapshot = client.snapshot().await.unwrap();
        assert_eq!(snapshot.devices.len(), 1);
        assert_eq!(snapshot.excluded_transports.offline, 1);
        assert_eq!(snapshot.excluded_transports.unsupported, 1);
        assert_eq!(
            snapshot.session(&snapshot.devices[0]).unwrap().session_id,
            "session-1"
        );
        assert_eq!(
            seen.lock().unwrap().as_slice(),
            &[("/api/v2/state".into(), false)]
        );
        client.invalidate_metadata().await;
        assert_eq!(client.snapshot().await.unwrap().devices.len(), 1);
        assert_eq!(seen.lock().unwrap().len(), 2);
        assert!(seen.lock().unwrap()[1].1);
        task.abort();
    }
    #[tokio::test]
    async fn unavailable_v2_state_never_falls_back_to_legacy_endpoints() {
        let (client, seen, task) = mock(false, true).await;
        assert!(client.snapshot().await.is_err());
        assert_eq!(
            seen.lock().unwrap().as_slice(),
            &[("/api/v2/state".into(), false)]
        );
        task.abort();
    }

    #[test]
    fn v2_identity_is_required() {
        assert!(serde_json::from_str::<Device>(
            r#"{"serial":"phone","state":"device","aliases":[]}"#
        )
        .is_err());
        assert!(serde_json::from_str::<SessionState>(r#"{"serial":"phone","device_id":"id","capture":{"profile":"balanced","short_edge":960,"max_size":1706,"script_size_override":false,"max_fps":30,"bit_rate":4000000},"script_active":false,"preview_profile":"eco","preview_mode":"off"}"#).is_err());
    }

    #[test]
    fn session_capture_is_required_and_has_a_fixed_preset() {
        let state: SessionState = serde_json::from_str(r#"{"serial":"phone","device_id":"id","session_id":"session","capture":{"profile":"balanced","short_edge":960,"max_size":1706,"script_size_override":false,"max_fps":30,"bit_rate":4000000},"script_active":false,"preview_profile":"eco","preview_mode":"off"}"#).unwrap();
        assert!(state.capture.valid());
        assert_eq!(state.capture.max_fps, 30);
        assert_eq!(state.capture.size_label(), "短边 960P");
        let mut scripted = state.capture.clone();
        scripted.short_edge = None;
        scripted.max_size = 1280;
        scripted.script_size_override = true;
        assert_eq!(scripted.size_label(), "脚本指定 · 最长边 1280");
        assert_eq!(scripted.max_fps, 30);
        let mut invalid = state.capture.clone();
        invalid.profile = "auto".into();
        assert!(!invalid.valid());
        assert!(serde_json::from_str::<SessionState>(r#"{"serial":"phone","device_id":"id","session_id":"session","preview_profile":"eco","preview_mode":"off"}"#).is_err());
    }

    #[test]
    fn advertised_web_address_is_a_plain_http_origin() {
        assert_eq!(
            validated_web_url("http://workstation.local:27180/").as_deref(),
            Some("http://workstation.local:27180/")
        );
        for bad in [
            "file:///tmp/page",
            "javascript:alert(1)",
            "http://user:secret@host/",
            "http://host/?token=secret",
            "http://host/api/v2",
        ] {
            assert!(validated_web_url(bad).is_none(), "{bad}");
        }
    }

    #[tokio::test]
    async fn partial_script_failure_does_not_hide_devices_or_enable_stale_controls() {
        let (client, _, task) = mock(true, false).await;
        let snapshot = client.snapshot().await.unwrap();
        assert_eq!(snapshot.devices.len(), 1);
        assert!(!snapshot.scripts_available);
        assert!(snapshot.runs_available);
        assert!(snapshot.partial());
        task.abort();
    }
    #[tokio::test]
    async fn connect_requires_online_target_and_pair_uses_verified_result() {
        let (client, _, task) = mock(false, false).await;
        assert!(client.connect("phone.example:5555").await.is_err());
        assert!(client.pair("phone.example:37123", "123456").await.unwrap());
        task.abort();
    }
    #[tokio::test]
    async fn conditional_preview_reuses_content_and_reset_drops_validators() {
        let (client, seen, task) = mock(false, false).await;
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
        let mut snapshot = Snapshot { devices: serde_json::from_str(r#"[{"serial":"a","device_id":"id-a","aliases":[],"state":"offline","model":"Same"},{"serial":"a-wifi","device_id":"id-a","aliases":[],"state":"device","model":"Same"},{"serial":"b","device_id":"id-b","aliases":[],"state":"device","model":"Same"}]"#).unwrap(), ..Default::default() };
        normalize_snapshot(&mut snapshot).unwrap();
        assert_eq!(snapshot.devices.len(), 2);
        assert_eq!(snapshot.devices[0].serial, "a-wifi");
    }

    #[test]
    fn ignores_unavailable_records_and_summarizes_excluded_transports() {
        let mut snapshot = Snapshot {
            devices: serde_json::from_str(r#"[{"serial":"phone","device_id":"id-a","aliases":[],"state":"device","model":"Phone"},{"serial":"old","device_id":"id-b","aliases":[],"state":"offline","model":null},{"serial":"waiting","device_id":"id-c","aliases":[],"state":"unauthorized","model":null}]"#).unwrap(),
            excluded_transports: ExcludedTransports { offline: 1, unauthorized: 1, unsupported: 1, checking: 2, unknown: 0 },
            ..Default::default()
        };
        normalize_snapshot(&mut snapshot).unwrap();
        assert_eq!(snapshot.devices.len(), 1);
        assert_eq!(
            snapshot.excluded_transports.summary(snapshot.devices.len()),
            "可用设备：1 台\n其他 ADB 连接：待授权 1 · 离线 1 · 不支持 1 · 检查中 2"
        );
        assert_eq!(ExcludedTransports::default().summary(0), "可用设备：0 台");
    }
}
