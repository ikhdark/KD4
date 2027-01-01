//! Owns discovering the app connectors a plugin declares.

use std::collections::HashSet;
use std::path::Path;

use codex_connectors::PluginAppDeclarations;
use codex_connectors::canonical_connector_id;
use codex_connectors::parse_plugin_app_config;
use codex_connectors::parse_plugin_app_config_value;
use codex_plugin::AppDeclaration;
use codex_utils_absolute_path::AbsolutePathBuf;
use serde_json::Value as JsonValue;
use tracing::warn;

use crate::loader::capabilities::default_config_path;
use crate::manifest::PluginManifestPaths;

const DEFAULT_APP_CONFIG_FILE: &str = ".app.json";

pub(crate) async fn load_plugin_apps_from_manifest(
    plugin_root: &Path,
    manifest_paths: &PluginManifestPaths,
) -> Vec<AppDeclaration> {
    discover_plugin_apps_from_manifest(plugin_root, manifest_paths)
        .await
        .apps
}

pub(crate) async fn discover_plugin_apps_from_manifest(
    plugin_root: &Path,
    manifest_paths: &PluginManifestPaths,
) -> PluginAppDiscovery {
    let root = plugin_root.to_path_buf();
    let mut discovery = PluginAppDiscovery {
        warnings: manifest_paths.warnings.apps.clone(),
        ..Default::default()
    };
    let manifest_paths = manifest_paths.clone();
    let paths = tokio::task::spawn_blocking(move || {
        plugin_app_config_paths(&root, &manifest_paths).map_err(|err| err.to_string())
    })
    .await
    .map_err(|err| err.to_string())
    .and_then(|result| result);
    let paths = match paths {
        Ok(paths) => paths,
        Err(err) => {
            warn!(
                target: "codex_core_plugins::loader",
                error = %err, "failed to inspect plugin app paths"
            );
            discovery.warnings.push("failed to inspect plugin app config paths".to_string());
            discovery.retryable_failure = true;
            return discovery;
        }
    };
    load_apps_from_paths(plugin_root, paths, discovery).await
}

pub fn plugin_app_declarations_from_value(value: &JsonValue) -> Vec<AppDeclaration> {
    let Ok(PluginAppDeclarations { mut apps, .. }) = parse_plugin_app_config_value(value.clone()) else {
        return Vec::new();
    };
    apps.retain(|app| canonical_connector_id(&app.connector_id.0).is_some());
    let mut seen_connector_ids = HashSet::new();
    apps.retain(|app| seen_connector_ids.insert(app.connector_id.0.clone()));
    apps
}

fn plugin_app_config_paths(
    plugin_root: &Path,
    manifest_paths: &PluginManifestPaths,
) -> std::io::Result<Vec<AbsolutePathBuf>> {
    if let Some(path) = &manifest_paths.apps {
        return Ok(vec![path.clone()]);
    }
    default_config_path(plugin_root, DEFAULT_APP_CONFIG_FILE)
}

async fn load_apps_from_paths(
    plugin_root: &Path,
    app_config_paths: Vec<AbsolutePathBuf>,
    mut discovery: PluginAppDiscovery,
) -> PluginAppDiscovery {
    for app_config_path in app_config_paths {
        let contents = match tokio::fs::read_to_string(app_config_path.as_path()).await {
            Ok(contents) => contents,
            Err(err) => {
                discovery.warnings.push(format!(
                    "failed to read plugin app config {} ({})",
                    app_config_path.display(),
                    err.kind()
                ));
                discovery.retryable_failure = true;
                continue;
            }
        };
        let PluginAppDeclarations { apps, errors } = match parse_plugin_app_config(&contents) {
            Ok(declarations) => declarations,
            Err(err) => {
                warn!(
                    target: "codex_core_plugins::loader",
                    path = %app_config_path.display(),
                    "failed to parse plugin app config: {err}"
                );
                discovery.warnings.push(format!(
                    "failed to parse plugin app config {} at line {}, column {}",
                    app_config_path.display(),
                    err.line(),
                    err.column()
                ));
                continue;
            }
        };

        discovery.warnings.extend(errors.into_iter().map(|error| {
            format!("invalid plugin app config {}: {error}", app_config_path.display())
        }));
        discovery.apps.extend(apps.into_iter().filter(|app| {
            if canonical_connector_id(&app.connector_id.0).is_none() {
                warn!(
                    target: "codex_core_plugins::loader",
                    plugin = %plugin_root.display(),
                    "plugin app config is missing an app id"
                );
                discovery.warnings.push(format!(
                    "plugin app config {} is missing an app id",
                    app_config_path.display()
                ));
                false
            } else {
                true
            }
        }));
    }
    discovery
}

#[derive(Debug, Default)]
pub(crate) struct PluginAppDiscovery {
    pub(crate) apps: Vec<AppDeclaration>,
    pub(crate) warnings: Vec<String>,
    pub(in crate::loader) retryable_failure: bool,
}
