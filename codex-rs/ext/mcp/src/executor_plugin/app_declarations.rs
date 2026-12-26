//! Owns reading the app declarations of a plugin in an execution environment.

use codex_connectors::canonical_connector_id;
use codex_connectors::parse_plugin_app_config;
use codex_core_plugins::ResolvedExecutorPlugin;
use codex_plugin::AppDeclaration;
use codex_plugin::PluginResourceLocator;
use codex_utils_path_uri::PathUri;
use std::io;
use std::time::Duration;
use thiserror::Error;

// Connector declarations are metadata, not bulk file payloads.
const MAX_APP_CONFIG_BYTES: usize = 1024 * 1024;
// This outer deadline also covers local I/O, connection readiness, and legacy
// remote peers that need two streams with separate deadlines for each RPC.
const APP_CONFIG_READ_TIMEOUT: Duration = Duration::from_secs(5 * 60);

/// Failure to load connector declarations from an executor plugin.
#[derive(Debug, Error)]
pub(super) enum LoadExecutorPluginConnectorsError {
    #[error("failed to read app config for selected plugin `{plugin_id}` at `{path}`: {source}")]
    ReadConfig {
        plugin_id: String,
        path: PathUri,
        #[source]
        source: io::Error,
    },
    #[error("failed to parse app config for selected plugin `{plugin_id}` at `{path}`: {source}")]
    ParseConfig {
        plugin_id: String,
        path: PathUri,
        #[source]
        source: serde_json::Error,
    },
}

/// Returns the connector declarations contributed by `plugin`.
pub(super) async fn load_executor_plugin_connectors(
    plugin: &ResolvedExecutorPlugin,
) -> Result<Vec<AppDeclaration>, LoadExecutorPluginConnectorsError> {
    let resolved_plugin = plugin.plugin();
    let plugin_id = resolved_plugin.selected_root_id();
    let Some(PluginResourceLocator::Environment {
        path: config_path, ..
    }) = resolved_plugin.manifest().paths.apps.as_ref()
    else {
        return Ok(Vec::new());
    };
    let contents = read_app_config(plugin, config_path)
        .await
        .map_err(|source| LoadExecutorPluginConnectorsError::ReadConfig {
            plugin_id: plugin_id.to_string(),
            path: config_path.clone(),
            source,
        })?;

    let mut declarations = parse_plugin_app_config(&contents).map_err(|source| {
        LoadExecutorPluginConnectorsError::ParseConfig {
            plugin_id: plugin_id.to_string(),
            path: config_path.clone(),
            source,
        }
    })?;
    declarations.retain(|declaration| {
        if canonical_connector_id(&declaration.connector_id.0).is_some() {
            return true;
        }
        tracing::warn!(
            plugin = plugin_id,
            path = %config_path,
            app = declaration.name,
            "ignoring selected executor plugin connector without an app id"
        );
        false
    });
    Ok(declarations)
}

async fn read_app_config(
    plugin: &ResolvedExecutorPlugin,
    config_path: &PathUri,
) -> io::Result<String> {
    let read = plugin.file_system().read_file_bounded(
        config_path,
        MAX_APP_CONFIG_BYTES,
    );
    let bytes = tokio::time::timeout(APP_CONFIG_READ_TIMEOUT, read)
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "app config read timed out"))??
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("app config exceeds {MAX_APP_CONFIG_BYTES} bytes or changed during the read"),
            )
        })?;
    String::from_utf8(bytes).map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))
}
