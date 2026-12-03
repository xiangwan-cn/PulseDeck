//! Compile-time plugin boundary for optional pages and cards.
//!
//! Plugins are registered only when their Cargo feature is enabled. Core
//! configuration stays generic and each plugin owns decoding its options.

use crate::core::config::{CardConfig, PageConfig};
use crate::core::error::AppError;
use tokio_util::sync::CancellationToken;

#[cfg(feature = "codex-quota")]
pub mod codex_quota;
#[cfg(feature = "pet-card")]
pub mod pet_card;
#[cfg(feature = "scrcpy-forge")]
pub mod scrcpy_forge;

#[derive(Clone)]
pub struct PluginContext {
    #[cfg_attr(
        not(any(feature = "scrcpy-forge", feature = "codex-quota")),
        allow(dead_code)
    )]
    pub handle: tokio::runtime::Handle,
    #[cfg_attr(not(feature = "pet-card"), allow(dead_code))]
    pub presentation: Option<CardPresentationHandle>,
    #[cfg_attr(
        not(any(
            feature = "pet-card",
            feature = "scrcpy-forge",
            feature = "codex-quota"
        )),
        allow(dead_code)
    )]
    pub runtime: crate::core::runtime::RuntimeHandle,
    #[cfg_attr(
        not(any(
            feature = "pet-card",
            feature = "scrcpy-forge",
            feature = "codex-quota"
        )),
        allow(dead_code)
    )]
    pub cancellation: CancellationToken,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CardPresentation {
    Normal,
    Quad,
    #[cfg_attr(not(feature = "pet-card"), allow(dead_code))]
    Expanded,
    #[cfg_attr(not(feature = "pet-card"), allow(dead_code))]
    Fullscreen,
}

#[derive(Clone)]
pub struct CardPresentationHandle {
    sender: async_channel::Sender<CardPresentation>,
    // Cloned receivers are used only to discard the previous pending request
    // when the bounded channel is full. The presentation owner still has the
    // receiver returned by channel(), so requests remain delivered to the
    // single GLib projection task.
    drain: async_channel::Receiver<CardPresentation>,
}

impl CardPresentationHandle {
    pub fn channel() -> (Self, async_channel::Receiver<CardPresentation>) {
        let (sender, receiver) = async_channel::bounded(1);
        (
            Self {
                sender,
                drain: receiver.clone(),
            },
            receiver,
        )
    }

    pub fn request(&self, presentation: CardPresentation) {
        match self.sender.try_send(presentation) {
            Ok(()) | Err(async_channel::TrySendError::Closed(_)) => {}
            Err(async_channel::TrySendError::Full(presentation)) => {
                let _ = self.drain.try_recv();
                let _ = self.sender.try_send(presentation);
            }
        }
    }

    #[cfg(feature = "pet-card")]
    pub fn close(&self) {
        self.sender.close();
    }
}

pub trait PagePlugin {
    fn kind(&self) -> &'static str;
    fn build(
        &self,
        context: &PluginContext,
        page: &PageConfig,
        options: &toml::Value,
    ) -> Result<gtk::Widget, AppError>;
}

/// Keep a plugin controller alive exactly as long as its page entry. Widget
/// callbacks may use weak controller references, avoiding ownership cycles.
pub struct BuiltCard {
    pub widget: gtk::Widget,
    pub controller: Option<std::rc::Rc<dyn std::any::Any>>,
}
impl From<gtk::Widget> for BuiltCard {
    fn from(widget: gtk::Widget) -> Self {
        Self {
            widget,
            controller: None,
        }
    }
}

pub trait CardPlugin {
    fn kind(&self) -> &'static str;
    fn build(
        &self,
        context: &PluginContext,
        card: &CardConfig,
        options: &toml::Value,
    ) -> Result<BuiltCard, AppError>;
}

/// Validate plugin-owned options without constructing GTK widgets. This is
/// used by the configuration checker and keeps plugin schema errors tied to
/// configuration rather than UI startup.
pub fn validate_config(config: &crate::core::config::AppConfig) -> Result<(), AppError> {
    #[cfg(feature = "scrcpy-forge")]
    let mut sf_endpoints = std::collections::HashSet::new();
    for page in &config.pages {
        let Some(kind) = page.kind.as_deref() else {
            continue;
        };
        let options = page
            .plugin
            .clone()
            .unwrap_or_else(|| toml::Value::Table(Default::default()));
        match kind {
            #[cfg(feature = "scrcpy-forge")]
            "scrcpy-forge" => {
                let parsed: scrcpy_forge::PageConfig = options.try_into().map_err(|error| {
                    AppError::Plugin(format!("invalid scrcpy-forge config: {error}"))
                })?;
                parsed.validate().map_err(AppError::Plugin)?;
                let endpoint = parsed.parsed_url().map_err(AppError::Plugin)?.as_str().trim_end_matches('/').to_owned();
                if !sf_endpoints.insert(endpoint) { return Err(AppError::Plugin("duplicate ScrcpyForge API page".into())); }
            }
            _ => {
                let _ = options;
                return Err(AppError::Unsupported(format!(
                    "page plugin `{kind}` is not available in this build"
                )));
            }
        }
    }
    for card in &config.cards {
        let Some(kind) = card.kind.as_deref() else {
            continue;
        };
        let options = card
            .plugin
            .clone()
            .unwrap_or_else(|| toml::Value::Table(Default::default()));
        match kind {
            #[cfg(feature = "codex-quota")]
            "codex-quota" => {
                let parsed: codex_quota::config::Config = options.try_into().map_err(|error| {
                    AppError::Plugin(format!("invalid codex-quota config: {error}"))
                })?;
                parsed.validate().map_err(AppError::Plugin)?;
            }

            #[cfg(feature = "pet-card")]
            "pet-card" => {
                let parsed: pet_card::config::PetConfig = options.try_into().map_err(|error| {
                    AppError::Plugin(format!("invalid pet-card config: {error}"))
                })?;
                parsed.validate().map_err(AppError::Plugin)?;
            }
            _ => {
                let _ = options;
                return Err(AppError::Unsupported(format!(
                    "card plugin `{kind}` is not available in this build"
                )));
            }
        }
    }
    Ok(())
}

fn page_plugins() -> Vec<Box<dyn PagePlugin>> {
    #[cfg(feature = "scrcpy-forge")]
    {
        vec![Box::new(scrcpy_forge::Plugin)]
    }
    #[cfg(not(feature = "scrcpy-forge"))]
    {
        Vec::new()
    }
}

fn card_plugins() -> Vec<Box<dyn CardPlugin>> {
    vec![
        #[cfg(feature = "pet-card")]
        Box::new(pet_card::Plugin),
        #[cfg(feature = "codex-quota")]
        Box::new(codex_quota::Plugin),
    ]
}

pub fn build_page(
    context: &PluginContext,
    page: &PageConfig,
) -> Result<Option<gtk::Widget>, AppError> {
    let Some(kind) = page.kind.as_deref() else {
        return Ok(None);
    };
    let Some(plugin) = page_plugins()
        .into_iter()
        .find(|plugin| plugin.kind() == kind)
    else {
        return Err(AppError::Unsupported(format!(
            "page plugin `{kind}` is not available in this build"
        )));
    };
    let options = page
        .plugin
        .as_ref()
        .cloned()
        .unwrap_or_else(|| toml::Value::Table(Default::default()));
    plugin.build(context, page, &options).map(Some)
}

pub fn build_card(
    context: &PluginContext,
    card: &CardConfig,
) -> Result<Option<BuiltCard>, AppError> {
    let Some(kind) = card.kind.as_deref() else {
        return Ok(None);
    };
    let Some(plugin) = card_plugins()
        .into_iter()
        .find(|plugin| plugin.kind() == kind)
    else {
        return Err(AppError::Unsupported(format!(
            "card plugin `{kind}` is not available in this build"
        )));
    };
    let options = card
        .plugin
        .clone()
        .unwrap_or_else(|| toml::Value::Table(Default::default()));
    plugin.build(context, card, &options).map(Some)
}
