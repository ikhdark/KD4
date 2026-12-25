//! Defines the plugin analytics payloads.

use codex_login::default_client::originator;
use codex_plugin::PluginId;
use codex_plugin::PluginTelemetryMetadata;
use serde::Serialize;

use crate::facts::PluginInstallRequested;
use crate::facts::PluginState;
use crate::facts::TrackEventsContext;

#[derive(Serialize)]
pub(crate) struct CodexPluginMetadata {
    pub(crate) plugin_id: Option<String>,
    pub(crate) remote_plugin_id: Option<String>,
    pub(crate) plugin_name: Option<String>,
    pub(crate) marketplace_name: Option<String>,
    pub(crate) mcp_server_count: Option<usize>,
    pub(crate) connector_ids: Option<Vec<String>>,
    pub(crate) product_client_id: Option<String>,
}

#[derive(Serialize)]
pub(crate) struct CodexPluginUsedMetadata {
    #[serde(flatten)]
    pub(crate) plugin: CodexPluginMetadata,
    pub(crate) mcp_server_names: Option<Vec<String>>,
    pub(crate) thread_id: Option<String>,
    pub(crate) turn_id: Option<String>,
    pub(crate) model_slug: Option<String>,
}

#[derive(Serialize)]
pub(crate) struct CodexPluginInstallRequestedPluginMetadata {
    pub(crate) plugin_id: String,
    pub(crate) remote_plugin_id: Option<String>,
    pub(crate) plugin_name: String,
    pub(crate) connector_ids: Vec<String>,
}

#[derive(Serialize)]
pub(crate) struct CodexPluginInstallRequestedMetadata {
    pub(crate) suggestion_id: String,
    pub(crate) plugins: Vec<CodexPluginInstallRequestedPluginMetadata>,
    pub(crate) source: crate::facts::PluginInstallRequestSource,
    pub(crate) thread_id: String,
    pub(crate) turn_id: String,
    pub(crate) model_slug: String,
    pub(crate) product_client_id: Option<String>,
}

#[derive(Serialize)]
pub(crate) struct CodexPluginInstallRequestedEventRequest {
    pub(crate) event_type: &'static str,
    pub(crate) event_params: CodexPluginInstallRequestedMetadata,
}

#[derive(Serialize)]
pub(crate) struct CodexPluginEventRequest {
    pub(crate) event_type: &'static str,
    pub(crate) event_params: CodexPluginMetadata,
}

#[derive(Serialize)]
pub(crate) struct CodexPluginInstallFailedMetadata {
    #[serde(flatten)]
    pub(crate) plugin: CodexPluginMetadata,
    pub(crate) source: crate::facts::PluginInstallSource,
    pub(crate) error_type: String,
}

#[derive(Serialize)]
pub(crate) struct CodexPluginInstallFailedEventRequest {
    pub(crate) event_type: &'static str,
    pub(crate) event_params: CodexPluginInstallFailedMetadata,
}

#[derive(Serialize)]
pub(crate) struct CodexPluginUsedEventRequest {
    pub(crate) event_type: &'static str,
    pub(crate) event_params: CodexPluginUsedMetadata,
}

pub(crate) fn plugin_state_event_type(state: PluginState) -> &'static str {
    match state {
        PluginState::Installed => "codex_plugin_installed",
        PluginState::Uninstalled => "codex_plugin_uninstalled",
        PluginState::Enabled => "codex_plugin_enabled",
        PluginState::Disabled => "codex_plugin_disabled",
    }
}

pub(crate) fn codex_plugin_metadata(plugin: PluginTelemetryMetadata) -> CodexPluginMetadata {
    codex_plugin_metadata_with_product_client_id(plugin, originator().value)
}

fn codex_plugin_metadata_with_product_client_id(
    plugin: PluginTelemetryMetadata,
    product_client_id: String,
) -> CodexPluginMetadata {
    let PluginTelemetryMetadata {
        plugin_id,
        remote_plugin_id,
        capability_summary,
    } = plugin;
    CodexPluginMetadata {
        plugin_id: plugin_id.as_ref().map(PluginId::as_key),
        remote_plugin_id,
        plugin_name: plugin_id
            .as_ref()
            .map(|plugin_id| plugin_id.plugin_name().to_string()),
        marketplace_name: plugin_id.map(|plugin_id| plugin_id.marketplace_name().to_string()),
        mcp_server_count: capability_summary
            .as_ref()
            .map(|summary| summary.mcp_server_names.len()),
        connector_ids: capability_summary.map(|summary| {
            summary
                .app_connector_ids
                .into_iter()
                .map(|connector_id| connector_id.0)
                .collect()
        }),
        product_client_id: Some(product_client_id),
    }
}

pub(crate) fn codex_plugin_install_requested_metadata(
    tracking: &TrackEventsContext,
    request: PluginInstallRequested,
) -> CodexPluginInstallRequestedMetadata {
    CodexPluginInstallRequestedMetadata {
        suggestion_id: request.suggestion_id,
        plugins: request
            .plugins
            .into_iter()
            .map(|plugin| CodexPluginInstallRequestedPluginMetadata {
                plugin_id: plugin.plugin_id,
                remote_plugin_id: plugin.remote_plugin_id,
                plugin_name: plugin.plugin_name,
                connector_ids: plugin.connector_ids,
            })
            .collect(),
        source: request.source,
        thread_id: tracking.thread_id.clone(),
        turn_id: tracking.turn_id.clone(),
        model_slug: tracking.model_slug.clone(),
        product_client_id: Some(tracking.product_client_id.clone()),
    }
}

pub(crate) fn codex_plugin_used_metadata(
    tracking: &TrackEventsContext,
    plugin: PluginTelemetryMetadata,
) -> CodexPluginUsedMetadata {
    let mcp_server_names = plugin
        .capability_summary
        .as_ref()
        .map(|summary| summary.mcp_server_names.clone());
    CodexPluginUsedMetadata {
        plugin: codex_plugin_metadata_with_product_client_id(
            plugin,
            tracking.product_client_id.clone(),
        ),
        mcp_server_names,
        thread_id: Some(tracking.thread_id.clone()),
        turn_id: Some(tracking.turn_id.clone()),
        model_slug: Some(tracking.model_slug.clone()),
    }
}
