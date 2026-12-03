use serde::{Deserialize, Serialize};

use crate::core::config::PageConfig as AppPageConfig;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PageConfig {
    #[serde(default = "default_api_url")]
    pub api_url: String,
    /// Name of an environment variable, never the token itself.
    #[serde(default = "default_auth_token_env")]
    pub auth_token_env: String,
    #[serde(default = "default_program")]
    pub daemon_program: String,
    #[serde(default)]
    pub daemon_args: Vec<String>,
    #[serde(default = "default_preview_interval")]
    pub preview_interval_seconds: u64,
    #[serde(default = "default_metadata_interval")]
    pub metadata_interval_seconds: u64,
    #[serde(default = "default_health_interval")]
    pub health_interval_seconds: u64,
    #[serde(default = "default_columns")]
    pub columns: u32,
    #[serde(default = "default_card_width")]
    pub card_width: i32,
    #[serde(default = "default_card_height")]
    pub card_height: i32,
    #[serde(default = "default_preview_height")]
    pub preview_height: i32,
    #[serde(default)]
    pub endpoints: Endpoints,
    #[serde(default)]
    pub cards: Vec<CardConfig>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Endpoints {
    #[serde(default = "health")]
    pub health: String,
    #[serde(default = "shutdown")]
    pub shutdown: String,
    #[serde(default = "devices")]
    pub devices: String,
    #[serde(default = "connect")]
    pub connect: String,
    #[serde(default = "pairing_services")]
    pub pairing_services: String,
    #[serde(default = "pair")]
    pub pair: String,
    #[serde(default = "state")]
    pub state: String,
    #[serde(default = "events")]
    pub events: String,
    #[serde(default = "preview_mode_endpoint")]
    pub preview_mode: String,
    #[serde(default = "preview_stream")]
    pub preview_stream: String,
    #[serde(default = "device_preview")]
    pub device_preview: String,
    #[serde(default = "session_preview")]
    pub session_preview: String,
    #[serde(default = "session_metrics")]
    pub session_metrics: String,
    #[serde(default = "metrics")]
    pub metrics: String,
    #[serde(default = "scripts")]
    pub tasks: String,
    #[serde(default = "runs")]
    pub task_runs: String,
    #[serde(default = "sessions")]
    pub sessions: String,
    #[serde(default = "session_start")]
    pub session_start: String,
    #[serde(default = "task_run")]
    pub task_run: String,
    #[serde(default = "task_stop")]
    pub task_stop: String,
    #[serde(default = "profile")]
    pub profile: String,
}

impl Default for Endpoints {
    fn default() -> Self {
        Self {
            health: health(),
            shutdown: shutdown(),
            devices: devices(),
            connect: connect(),
            pairing_services: pairing_services(),
            pair: pair(),
            state: state(),
            events: events(),
            preview_mode: preview_mode_endpoint(),
            preview_stream: preview_stream(),
            device_preview: device_preview(),
            session_preview: session_preview(),
            session_metrics: session_metrics(),
            metrics: metrics(),
            tasks: scripts(),
            task_runs: runs(),
            sessions: sessions(),
            session_start: session_start(),
            task_run: task_run(),
            task_stop: task_stop(),
            profile: profile(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CardConfig {
    pub role: String,
    pub title: String,
    #[serde(default)]
    pub order: i32,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub icon: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
}

fn default_api_url() -> String {
    "http://127.0.0.1:27180/api/v1".into()
}
fn default_auth_token_env() -> String {
    "SCRCPYFORGE_AUTH_TOKEN".into()
}
fn default_program() -> String {
    "forge-daemon".into()
}
fn default_preview_interval() -> u64 {
    5
}
fn default_metadata_interval() -> u64 {
    10
}
fn default_health_interval() -> u64 {
    3
}
fn default_columns() -> u32 {
    3
}
fn default_card_width() -> i32 {
    180
}
fn default_card_height() -> i32 {
    252
}
fn default_preview_height() -> i32 {
    180
}
fn default_true() -> bool {
    true
}

fn default_cards() -> Vec<CardConfig> {
    vec![
        CardConfig {
            role: "backend".into(),
            title: "ScrcpyForge".into(),
            order: 10,
            enabled: true,
            icon: None,
            description: Some("后端运行状态与启停开关".into()),
        },
        CardConfig {
            role: "devices".into(),
            title: "设备预览".into(),
            order: 20,
            enabled: true,
            icon: None,
            description: Some("每台设备生成一张独立预览卡".into()),
        },
        CardConfig {
            role: "scripts".into(),
            title: "设备脚本".into(),
            order: 30,
            enabled: true,
            icon: None,
            description: Some("每台设备生成一张对应脚本卡".into()),
        },
    ]
}
fn health() -> String {
    "health".into()
}
fn shutdown() -> String {
    "shutdown".into()
}
fn devices() -> String {
    "devices".into()
}
fn connect() -> String {
    "devices/connect".into()
}
fn pairing_services() -> String {
    "devices/pairing-services".into()
}
fn pair() -> String {
    "devices/pair".into()
}
fn events() -> String {
    "events".into()
}
fn state() -> String {
    "state".into()
}
fn preview_mode_endpoint() -> String {
    "sessions/{serial}/preview-mode".into()
}
fn preview_stream() -> String {
    "sessions/{serial}/preview".into()
}
fn device_preview() -> String {
    "devices/{serial}/screenshot".into()
}
fn session_preview() -> String {
    "sessions/{serial}/frame.jpg".into()
}
fn session_metrics() -> String {
    "sessions/{serial}/metrics".into()
}
fn metrics() -> String {
    "metrics".into()
}
fn scripts() -> String {
    "scripts".into()
}
fn runs() -> String {
    "scripts/runs".into()
}
fn sessions() -> String {
    "sessions".into()
}
fn session_start() -> String {
    "sessions/{serial}/start".into()
}
fn task_run() -> String {
    "scripts/run-named".into()
}
fn task_stop() -> String {
    "scripts/devices/{serial}/stop".into()
}
fn profile() -> String {
    "sessions/{serial}/{kind}".into()
}

impl Default for PageConfig {
    fn default() -> Self {
        Self {
            api_url: default_api_url(),
            auth_token_env: default_auth_token_env(),
            daemon_program: default_program(),
            daemon_args: vec![],
            preview_interval_seconds: default_preview_interval(),
            metadata_interval_seconds: default_metadata_interval(),
            health_interval_seconds: default_health_interval(),
            columns: default_columns(),
            card_width: default_card_width(),
            card_height: default_card_height(),
            preview_height: default_preview_height(),
            endpoints: Endpoints::default(),
            cards: default_cards(),
        }
    }
}

impl PageConfig {
    pub(crate) fn parsed_url(&self) -> Result<reqwest::Url, String> {
        if self.api_url.len() > 4096 {
            return Err("api_url is too long".into());
        }
        let url =
            reqwest::Url::parse(&self.api_url).map_err(|_| "api_url is invalid".to_owned())?;
        if !matches!(url.scheme(), "http" | "https")
            || url.host().is_none()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
        {
            return Err(
                "api_url must be an HTTP(S) base URL without credentials, query or fragment".into(),
            );
        }
        Ok(url)
    }
    pub(crate) fn auth_token(&self) -> Result<Option<String>, String> {
        if self.auth_token_env.is_empty()
            || self.auth_token_env.len() > 128
            || !self
                .auth_token_env
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_')
        {
            return Err("auth_token_env must be an environment variable name".into());
        }
        match std::env::var(&self.auth_token_env) {
            Ok(token)
                if token.len() >= 16
                    && token.len() <= 4096
                    && token.bytes().all(|b| b.is_ascii_graphic()) =>
            {
                Ok(Some(token))
            }
            Ok(_) => {
                Err("ScrcpyForge authentication token has invalid length or characters".into())
            }
            Err(std::env::VarError::NotPresent) => Ok(None),
            Err(_) => Err("ScrcpyForge authentication token is not valid text".into()),
        }
    }
    pub(crate) fn is_local(&self) -> bool {
        self.parsed_url().is_ok_and(|url| is_loopback_url(&url))
    }
    pub(crate) fn validate(&self) -> Result<(), String> {
        let parsed = self.parsed_url()?;
        let token = self.auth_token()?;
        if !is_loopback_url(&parsed) && (parsed.scheme() != "https" || token.is_none()) {
            return Err("remote ScrcpyForge requires HTTPS and an authentication token environment variable".into());
        }
        if self.daemon_program.trim().is_empty() || self.daemon_program.len() > 4096 {
            return Err("daemon_program must be 1..=4096 bytes".into());
        }
        if self.daemon_args.len() > 128 || self.daemon_args.iter().any(|arg| arg.len() > 16 * 1024)
        {
            return Err(
                "daemon_args cannot contain more than 128 entries or 16 KiB arguments".into(),
            );
        }
        if self.preview_interval_seconds == 0 || self.preview_interval_seconds > 3600 {
            return Err("preview_interval_seconds must be between 1 and 3600".into());
        }
        if self.metadata_interval_seconds == 0 || self.metadata_interval_seconds > 3600 {
            return Err("metadata_interval_seconds must be between 1 and 3600".into());
        }
        if self.health_interval_seconds == 0 || self.health_interval_seconds > 3600 {
            return Err("health_interval_seconds must be between 1 and 3600".into());
        }
        if !(1..=12).contains(&self.columns)
            || !(64..=4096).contains(&self.card_width)
            || !(64..=4096).contains(&self.card_height)
            || !(32..=4096).contains(&self.preview_height)
        {
            return Err("columns/card dimensions are outside the supported bounds".into());
        }
        for (name, endpoint) in [
            ("health", &self.endpoints.health),
            ("shutdown", &self.endpoints.shutdown),
            ("devices", &self.endpoints.devices),
            ("connect", &self.endpoints.connect),
            ("pairing_services", &self.endpoints.pairing_services),
            ("pair", &self.endpoints.pair),
            ("state", &self.endpoints.state),
            ("events", &self.endpoints.events),
            ("preview_mode", &self.endpoints.preview_mode),
            ("preview_stream", &self.endpoints.preview_stream),
            ("device_preview", &self.endpoints.device_preview),
            ("session_preview", &self.endpoints.session_preview),
            ("session_metrics", &self.endpoints.session_metrics),
            ("metrics", &self.endpoints.metrics),
            ("tasks", &self.endpoints.tasks),
            ("task_runs", &self.endpoints.task_runs),
            ("sessions", &self.endpoints.sessions),
            ("session_start", &self.endpoints.session_start),
            ("task_run", &self.endpoints.task_run),
            ("task_stop", &self.endpoints.task_stop),
            ("profile", &self.endpoints.profile),
        ] {
            let path = endpoint.trim_start_matches('/');
            if path.is_empty()
                || endpoint.len() > 512
                || endpoint
                    .chars()
                    .any(|c| c.is_control() || c.is_whitespace())
                || endpoint.contains("://")
                || endpoint.contains('\\')
                || endpoint.contains('?')
                || endpoint.contains('#')
                || path
                    .split('/')
                    .any(|segment| segment == "." || segment == "..")
            {
                return Err(format!(
                    "endpoint `{name}` must be a relative API path of 1..=512 bytes"
                ));
            }
        }
        if self.cards.len() > 32 {
            return Err("cards cannot contain more than 32 entries".into());
        }
        let mut roles = std::collections::HashSet::new();
        for card in &self.cards {
            if !matches!(card.role.as_str(), "backend" | "devices" | "scripts")
                || !roles.insert(card.role.as_str())
            {
                return Err(format!(
                    "unknown or duplicate ScrcpyForge card role: {}",
                    card.role
                ));
            }
            if card.title.trim().is_empty() || card.title.len() > 256 {
                return Err("plugin card titles must be 1..=256 bytes".into());
            }
            if card
                .description
                .as_ref()
                .is_some_and(|text| text.len() > 4096)
            {
                return Err("plugin card descriptions cannot exceed 4096 bytes".into());
            }
        }
        Ok(())
    }
}

pub(crate) fn is_loopback_url(url: &reqwest::Url) -> bool {
    url.host_str().is_some_and(|host| {
        host.eq_ignore_ascii_case("localhost")
            || host
                .trim_matches(['[', ']'])
                .parse::<std::net::IpAddr>()
                .is_ok_and(|ip| ip.is_loopback())
    })
}

pub(crate) fn default_page() -> AppPageConfig {
    AppPageConfig {
        id: "scrcpy-forge".into(),
        title: "设备".into(),
        icon: Some("phone-symbolic".into()),
        order: 25,
        kind: Some("scrcpy-forge".into()),
        plugin: Some(toml::Value::try_from(PageConfig::default()).expect("SF defaults serialize")),
    }
}

#[cfg(test)]
mod tests {
    use super::{default_page, PageConfig};

    #[test]
    fn bundled_example_is_valid() {
        let config: crate::core::config::ConfigFragment =
            toml::from_str(include_str!("config.example.toml")).unwrap();
        let page = &config.pages[0];
        assert_eq!(page.kind.as_deref(), Some("scrcpy-forge"));
        let plugin: PageConfig = page.plugin.clone().unwrap().try_into().unwrap();
        assert_eq!(plugin.endpoints.tasks, "scripts");
        assert_eq!(plugin.cards.len(), 3);
    }

    #[test]
    fn rejects_duplicate_roles_and_unsafe_remote_config() {
        let mut config = PageConfig::default();
        config.cards.push(config.cards[0].clone());
        assert!(config.validate().is_err());
        config.cards.pop();
        config.api_url = "http://example.invalid/api/v1".into();
        assert!(config.validate().is_err());
        config.api_url = "http://[::1]:27180/api/v1".into();
        assert!(config.is_local());
    }

    #[test]
    fn compiled_feature_page_is_ready_without_manual_configuration() {
        let page = default_page();
        assert_eq!(page.id, "scrcpy-forge");
        assert_eq!(page.kind.as_deref(), Some("scrcpy-forge"));
        let config: PageConfig = page.plugin.unwrap().try_into().unwrap();
        assert_eq!(config.api_url, "http://127.0.0.1:27180/api/v1");
        assert_eq!(config.cards.len(), 3);
    }
}
