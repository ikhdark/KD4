//! Owns which configuration the server starts with.

use crate::APP_SERVER_LOG_TARGET;
use crate::config_manager::ConfigManager;
use crate::startup::finish_startup_config_loaders;
use crate::startup::install_config_loaders_from_config;
use codex_app_server_config::config_warnings::config_warning_from_error;
use codex_app_server_protocol_types::ConfigWarningNotification;
use codex_core::config::Config;
use codex_login::AuthManager;
use std::io::ErrorKind;
use std::io::Result as IoResult;
use std::sync::Arc;
use tracing::warn;

pub(crate) struct EffectiveConfig {
    pub(crate) config: Config,
    pub(crate) auth_manager: Arc<AuthManager>,
    /// False when the configuration is unusable and the defaults replace it.
    pub(crate) resolved: bool,
    pub(crate) warnings: Vec<ConfigWarningNotification>,
}

pub(crate) async fn load_effective_config(
    config_manager: &ConfigManager,
    strict_config: bool,
) -> IoResult<EffectiveConfig> {
    let mut config_warnings = Vec::new();
    // Startup config keeps the launch directory's project context; threadless
    // `load_latest_config(None)` requests are global.
    let startup_cwd = std::env::current_dir().ok();
    let bootstrap = match config_manager
        .load_latest_config(startup_cwd.clone())
        .await
    {
        Ok(config) => {
            let auth_manager = install_config_loaders_from_config(config_manager, &config).await;
            Some((config, auth_manager))
        }
        Err(err) => {
            warn!(
                target: APP_SERVER_LOG_TARGET,
                error = %err,
                "failed to preload startup config; managed config loaders will use the effective startup configuration if startup continues"
            );
            // Non-strict startup reports the configuration error below and falls back to
            // defaults. The effective startup config still installs loader handles before
            // request processing starts, so a preload failure does not leave the manager
            // permanently on the bootstrap no-op loaders.
            None
        }
    };
    let (config, auth_manager, config_resolved) = match config_manager
        .load_latest_config(startup_cwd)
        .await
    {
        Ok(config) => {
            let auth_manager =
                finish_startup_config_loaders(config_manager, &config, bootstrap).await;
            (config, auth_manager, true)
        }
        Err(err) => {
            if strict_config {
                return Err(err);
            }

            drop(bootstrap);
            let message = config_warning_from_error("Invalid configuration; using defaults.", &err);
            config_warnings.push(message);
            let default_config = config_manager.load_default_config().await.map_err(|e| {
                std::io::Error::new(
                    ErrorKind::InvalidData,
                    format!("error loading default config after config error: {e}"),
                )
            })?;
            let auth_manager =
                install_config_loaders_from_config(config_manager, &default_config).await;
            (default_config, auth_manager, false)
        }
    };
    Ok(EffectiveConfig {
        config,
        auth_manager,
        resolved: config_resolved,
        warnings: config_warnings,
    })
}
