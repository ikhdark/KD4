//! Owns discovering the hooks a plugin bundles.

use std::fs;

use codex_config::HooksFile;
use codex_plugin::PluginHookSource;
use codex_plugin::PluginId;
use codex_plugin::find_plugin_manifest_path;
use codex_utils_absolute_path::AbsolutePathBuf;

use crate::loader::capabilities::default_config_path;
use crate::manifest::PluginManifestHooks;
use crate::manifest::PluginManifestPaths;

const DEFAULT_HOOKS_CONFIG_FILE: &str = "hooks/hooks.json";

#[derive(Default)]
pub(in crate::loader) struct PluginHookDiscovery {
    pub(in crate::loader) sources: Vec<PluginHookSource>,
    pub(in crate::loader) warnings: Vec<String>,
    pub(in crate::loader) retryable_failure: bool,
}

// Discover plugin-bundled hooks from manifest `hooks` entries when present
// (path, paths, inline object, or inline objects), otherwise from the default
// `hooks/hooks.json` file.
pub fn load_plugin_hooks(
    plugin_root: &AbsolutePathBuf,
    plugin_id: &PluginId,
    plugin_data_root: &AbsolutePathBuf,
    manifest_paths: &PluginManifestPaths,
) -> (Vec<PluginHookSource>, Vec<String>) {
    let discovery = discover_plugin_hooks(plugin_root, plugin_id, plugin_data_root, manifest_paths);
    (discovery.sources, discovery.warnings)
}

pub(in crate::loader) fn discover_plugin_hooks(
    plugin_root: &AbsolutePathBuf,
    plugin_id: &PluginId,
    plugin_data_root: &AbsolutePathBuf,
    manifest_paths: &PluginManifestPaths,
) -> PluginHookDiscovery {
    let mut discovery = PluginHookDiscovery {
        warnings: manifest_paths.warnings.hooks.clone(),
        ..Default::default()
    };
    match &manifest_paths.hooks {
        Some(PluginManifestHooks::Paths(paths)) => {
            for path in paths {
                append_plugin_hook_file(plugin_root, plugin_id, plugin_data_root, path, &mut discovery);
            }
        }
        Some(PluginManifestHooks::Inline(hooks_files)) => {
            let manifest_path = find_plugin_manifest_path(plugin_root.as_path())
                .and_then(|path| AbsolutePathBuf::try_from(path).ok())
                .unwrap_or_else(|| plugin_root.join(".codex-plugin/plugin.json"));
            for (index, hooks_file) in hooks_files.iter().enumerate() {
                if hooks_file.hooks.is_empty() {
                    continue;
                }
                discovery.sources.push(PluginHookSource {
                    plugin_id: plugin_id.clone(),
                    plugin_root: plugin_root.clone(),
                    plugin_data_root: plugin_data_root.clone(),
                    source_path: manifest_path.clone(),
                    source_relative_path: format!("plugin.json#hooks[{index}]"),
                    hooks: hooks_file.hooks.clone(),
                });
            }
        }
        None => match default_config_path(plugin_root.as_path(), DEFAULT_HOOKS_CONFIG_FILE) {
            Ok(paths) => {
                for path in paths {
                    append_plugin_hook_file(plugin_root, plugin_id, plugin_data_root, &path, &mut discovery);
                }
            }
            Err(err) => {
                let path = plugin_root.join(DEFAULT_HOOKS_CONFIG_FILE);
                discovery.warnings.push(format!(
                    "failed to inspect plugin hooks config {}: {err}",
                    path.display()
                ));
                discovery.retryable_failure = true;
            }
        },
    }
    discovery
}

// Append one resolved plugin hook file, keeping source metadata for runtime
// reporting and collecting load warnings for startup surfacing.
fn append_plugin_hook_file(
    plugin_root: &AbsolutePathBuf,
    plugin_id: &PluginId,
    plugin_data_root: &AbsolutePathBuf,
    path: &AbsolutePathBuf,
    discovery: &mut PluginHookDiscovery,
) {
    let contents = match fs::read_to_string(path.as_path()) {
        Ok(contents) => contents,
        Err(err) => {
            discovery.warnings.push(format!(
                "failed to read plugin hooks config {}: {err}",
                path.display()
            ));
            discovery.retryable_failure = true;
            return;
        }
    };
    let parsed = match serde_json::from_str::<HooksFile>(&contents) {
        Ok(parsed) => parsed,
        Err(err) => {
            discovery.warnings.push(format!(
                "failed to parse plugin hooks config {}: {err}",
                path.display()
            ));
            return;
        }
    };
    if parsed.hooks.is_empty() {
        return;
    }

    let source_relative_path = path
        .as_path()
        .strip_prefix(plugin_root.as_path())
        .unwrap_or(path.as_path())
        .to_string_lossy()
        .replace('\\', "/");

    discovery.sources.push(PluginHookSource {
        plugin_id: plugin_id.clone(),
        plugin_root: plugin_root.clone(),
        plugin_data_root: plugin_data_root.clone(),
        source_path: path.clone(),
        source_relative_path,
        hooks: parsed.hooks,
    });
}
