//! Optional Codex quota card. Network, credentials, login and UI live here;
//! core configuration contains no provider-specific fields or actions.
pub(crate) mod config;
mod daemon;
mod login;
mod model;
mod reset;
mod secrets;
mod service;
mod storage;
mod ui;

pub struct Plugin;
impl crate::plugins::CardPlugin for Plugin {
    fn kind(&self) -> &'static str {
        "codex-quota"
    }
    fn build(
        &self,
        context: &crate::plugins::PluginContext,
        card: &crate::core::config::CardConfig,
        options: &toml::Value,
    ) -> Result<crate::plugins::BuiltCard, crate::core::error::AppError> {
        let config: config::Config = options.clone().try_into().map_err(|e| {
            crate::core::error::AppError::Plugin(format!("invalid codex-quota config: {e}"))
        })?;
        config
            .validate()
            .map_err(crate::core::error::AppError::Plugin)?;
        ui::build(context, card, config.resolve()).map_err(crate::core::error::AppError::Plugin)
    }
}
