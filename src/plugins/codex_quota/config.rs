use serde::Deserialize;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub accounts_file: PathBuf,
    pub credentials_dir: PathBuf,
    pub cache_file: PathBuf,
    pub codex_home: PathBuf,
    pub codex_binary: PathBuf,
    pub proxy: Option<String>,
    pub timeout_seconds: u64,
    pub max_parallel: usize,
    pub details_ttl_seconds: u64,
    pub reset_below_percent: f64,
    /// Opt in to the desktop Secret Service via libsecret's secret-tool.
    pub credential_store: CredentialStore,
}
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum CredentialStore {
    #[default]
    File,
    Keyring,
}
fn home() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
}
pub fn state_dir() -> PathBuf {
    std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home().join(".local/state"))
        .join("pulsedeck")
}
impl Default for Config {
    fn default() -> Self {
        Self {
            accounts_file: crate::core::config::config_dir().join("codex-accounts.json"),
            credentials_dir: state_dir().join("codex-accounts"),
            cache_file: state_dir().join("codex-quota/cache.json"),
            codex_home: std::env::var_os("CODEX_HOME")
                .map(PathBuf::from)
                .unwrap_or_else(|| home().join(".codex")),
            codex_binary: "codex".into(),
            proxy: None,
            timeout_seconds: 15,
            max_parallel: 4,
            details_ttl_seconds: 300,
            reset_below_percent: 5.0,
            credential_store: CredentialStore::File,
        }
    }
}
pub fn expand(path: &Path) -> PathBuf {
    if path == Path::new("~") {
        return home();
    }
    if let Ok(rest) = path.strip_prefix("~/") {
        return home().join(rest);
    }
    path.to_path_buf()
}
impl Config {
    pub fn validate(&self) -> Result<(), String> {
        if !self.reset_below_percent.is_finite()
            || !(0.0..=100.0).contains(&self.reset_below_percent)
        {
            return Err("codex-quota: reset_below_percent must be within 0..100".into());
        }
        if !(3..=30).contains(&self.timeout_seconds)
            || !(1..=4).contains(&self.max_parallel)
            || !(60..=86400).contains(&self.details_ttl_seconds)
        {
            return Err(
                "codex-quota: timeout must be 3..30, parallelism 1..4 and detail TTL 60..86400"
                    .into(),
            );
        }
        if [
            &self.accounts_file,
            &self.credentials_dir,
            &self.cache_file,
            &self.codex_home,
            &self.codex_binary,
        ]
        .iter()
        .any(|p| p.as_os_str().is_empty())
        {
            return Err("codex-quota: paths must not be empty".into());
        }
        if let Some(proxy) = &self.proxy {
            reqwest::Proxy::all(proxy).map_err(|_| "codex-quota: invalid proxy".to_string())?;
        }
        Ok(())
    }
    pub fn resolve(mut self) -> Self {
        self.accounts_file = expand(&self.accounts_file);
        self.credentials_dir = expand(&self.credentials_dir);
        self.cache_file = expand(&self.cache_file);
        self.codex_home = expand(&self.codex_home);
        self.codex_binary = expand(&self.codex_binary);
        self
    }
}
pub fn default_card() -> crate::core::config::CardConfig {
    use crate::{core::config::CardRuntimeConfig, model::card_model::RendererKind};
    crate::core::config::CardConfig {
        id: "codex-weekly".into(),
        title: "Codex 周限".into(),
        page: "monitor".into(),
        order: 65,
        renderer: RendererKind::Progress,
        refresh_interval: 60,
        enabled: true,
        icon: Some("alarm-symbolic".into()),
        description: Some("Codex 账号与剩余额度".into()),
        source: None,
        display: None,
        cache_ttl_seconds: None,
        schedule: None,
        click_action: None,
        kind: Some("codex-quota".into()),
        plugin: Some(toml::Value::Table(Default::default())),
        runtime: CardRuntimeConfig::default(),
    }
}
