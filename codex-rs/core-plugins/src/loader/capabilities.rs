//! Summarizing what a plugin directory provides, and finding a component's default file.

use crate::manifest::load_plugin_manifest;
use codex_mcp::PluginFolders;
use codex_plugin::PluginCapabilitySummary;
use codex_plugin::PluginId;
use codex_plugin::app_connector_ids_from_declarations;
use codex_utils_absolute_path::AbsolutePathBuf;
use std::fs;
use std::io;
use std::path::Path;
use tracing::warn;
use crate::loader::apps::load_plugin_apps_from_manifest;
use crate::loader::mcp_servers::discover_plugin_mcp_servers_from_manifest;
use codex_plugin::AppDeclaration;

const NOTHING_USABLE: &str = "it provides no MCP server or hook, so nothing of it works here";

/// Parts of a valid plugin that this program cannot use: it runs no apps and no skills.
pub(crate) fn unusable_parts(apps: &[AppDeclaration], nothing_else: bool) -> Vec<String> {
    let mut parts = apps
        .iter()
        .filter(|app| app.required)
        .map(|app| format!("it cannot work without the app `{}`, which is not available here", app.name))
        .collect::<Vec<_>>();
    if nothing_else && parts.is_empty() {
        parts.push(NOTHING_USABLE.to_string());
    }
    parts
}

pub(super) fn default_config_path(plugin_root: &Path, name: &str) -> std::io::Result<Vec<AbsolutePathBuf>> {
    let path = plugin_root.join(name);
    match fs::metadata(&path) {
        Ok(metadata) if metadata.is_file() => Ok(vec![AbsolutePathBuf::try_from(path)?]),
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{} is not a regular file", path.display()),
        )),
        Err(err) if matches!(err.kind(), io::ErrorKind::NotFound | io::ErrorKind::NotADirectory) => {
            Ok(Vec::new())
        }
        Err(err) => Err(err),
    }
}

pub async fn plugin_capability_summary_from_root(
    plugin_id: &PluginId,
    plugin_root: &AbsolutePathBuf,
) -> Option<PluginCapabilitySummary> {
    let root = plugin_root.clone();
    let manifest = tokio::task::spawn_blocking(move || {
        let manifest = load_plugin_manifest(root.as_path())?;
        Some(manifest)
    })
    .await
    .unwrap_or_else(|err| {
        warn!(
            target: "codex_core_plugins::loader",
            error = %err, "failed to inspect plugin capabilities"
        );
        None
    })?;

    let (mcp_discovery, app_declarations) = tokio::join!(
        discover_plugin_mcp_servers_from_manifest(
            PluginFolders { root: plugin_root.as_path(), data: None },
            &manifest.paths,
            /*plugin_policy*/ None,
        ),
        load_plugin_apps_from_manifest(plugin_root.as_path(), &manifest.paths),
    );
    let mut mcp_server_names = mcp_discovery.mcp_servers.into_keys().collect::<Vec<_>>();
    mcp_server_names.sort_unstable();
    mcp_server_names.dedup();

    let app_connector_ids = app_connector_ids_from_declarations(&app_declarations);

    Some(PluginCapabilitySummary {
        config_name: plugin_id.as_key(),
        display_name: plugin_id.plugin_name().to_string(),
        description: None,
        mcp_server_names,
        app_connector_ids,
    })
}
