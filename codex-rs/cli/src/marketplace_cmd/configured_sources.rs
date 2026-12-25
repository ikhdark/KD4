//! Owns checking that configured marketplaces have a usable local snapshot.

use std::collections::HashMap;
use std::path::Path;
use std::path::PathBuf;

use codex_config::types::MarketplaceSourceType;
use codex_core_plugins::OPENAI_BUNDLED_MARKETPLACE_NAME;
use codex_core_plugins::PluginsConfigInput;
use codex_core_plugins::allowed_configured_marketplace_names;
use codex_core_plugins::installed_marketplaces::marketplace_install_root;
use codex_core_plugins::installed_marketplaces::resolve_configured_marketplace_root;
use codex_core_plugins::marketplace::MARKETPLACE_MANIFEST_MISSING;
use codex_core_plugins::marketplace::MarketplaceListError;
use codex_core_plugins::marketplace::find_marketplace_manifest_path;
use codex_plugin::validate_plugin_segment;
use codex_utils_absolute_path::AbsolutePathBuf;
use serde::Serialize;

const OPENAI_BUNDLED_ALPHA_MARKETPLACE_NAME: &str = "openai-bundled-alpha";

const OPENAI_PRIMARY_RUNTIME_MARKETPLACE_NAME: &str = "openai-primary-runtime";

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct JsonMarketplaceSource {
    source_type: String,
    pub(super) source: String,
}

impl JsonMarketplaceSource {
    pub(super) fn from_config(marketplace: &toml::Value) -> Option<Self> {
        // Preserve unrecognized source types in the plugin list JSON.
        Some(Self {
            source_type: marketplace.get("source_type")?.as_str()?.to_owned(),
            source: marketplace.get("source")?.as_str()?.to_owned(),
        })
    }
}

pub(super) fn configured_marketplaces(plugins_input: &PluginsConfigInput, codex_home: &Path) -> toml::Table {
    let mut user_config = plugins_input.config_layer_stack.effective_config();
    let Some(toml::Value::Table(mut marketplaces)) = user_config
        .as_table_mut()
        .and_then(|table| table.remove("marketplaces"))
    else {
        return toml::Table::new();
    };
    let allowed = allowed_configured_marketplace_names(&plugins_input.config_layer_stack, codex_home);
    marketplaces.retain(|name, _| allowed.contains(name));
    marketplaces
}

pub(crate) fn configured_marketplace_sources(
    plugins_input: &PluginsConfigInput,
    codex_home: &Path,
) -> HashMap<String, JsonMarketplaceSource> {
    configured_marketplaces(plugins_input, codex_home)
        .into_iter()
        .filter_map(|(name, marketplace)| Some((name, JsonMarketplaceSource::from_config(&marketplace)?)))
        .collect()
}

pub(crate) struct ConfiguredMarketplaceSnapshotIssue {
    pub(crate) marketplace_name: String,
    pub(crate) path: PathBuf,
    pub(crate) message: String,
}

impl std::fmt::Display for ConfiguredMarketplaceSnapshotIssue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "- `{}` at {}: {}",
            self.marketplace_name,
            self.path.display(),
            self.message
        )
    }
}

pub(crate) fn configured_marketplace_snapshot_issues(
    codex_home: &std::path::Path,
    plugins_input: &PluginsConfigInput,
    load_errors: &[MarketplaceListError],
    marketplace_name: Option<&str>,
) -> Vec<ConfiguredMarketplaceSnapshotIssue> {
    let default_install_root = marketplace_install_root(codex_home);
    configured_marketplace_snapshot_issues_with(
        codex_home,
        plugins_input,
        load_errors,
        marketplace_name,
        |configured_name, marketplace, root, is_git| {
            if is_git {
                resolve_configured_marketplace_root(
                    configured_name,
                    marketplace,
                    &default_install_root,
                )?;
            }
            Some(find_marketplace_manifest_path(root))
        },
    )
}

pub(super) fn configured_source_type(marketplace: &toml::Value) -> Option<MarketplaceSourceType> {
    let value = marketplace.get("source_type")?;
    value.as_str()?;
    value.clone().try_into().ok()
}

pub(super) fn configured_marketplace_candidate_root(
    configured_name: &str,
    source_type: MarketplaceSourceType,
    source: Option<&str>,
    default_install_root: &Path,
) -> Option<PathBuf> {
    // This is a config-only projection, not a filesystem resolution.
    match source_type {
        MarketplaceSourceType::Git => Some(default_install_root.join(configured_name)),
        MarketplaceSourceType::Local => source.filter(|source| !source.is_empty()).map(PathBuf::from),
    }
}

pub(super) fn configured_marketplace_snapshot_issues_with(
    codex_home: &Path,
    plugins_input: &PluginsConfigInput,
    load_errors: &[MarketplaceListError],
    marketplace_name: Option<&str>,
    mut observed_manifest: impl FnMut(&str, &toml::Value, &Path, bool) -> Option<Option<AbsolutePathBuf>>,
) -> Vec<ConfiguredMarketplaceSnapshotIssue> {
    let configured_marketplaces = configured_marketplaces(plugins_input, codex_home);

    let default_install_root = marketplace_install_root(codex_home);
    let mut listing_paths = Vec::new();
    let mut issues = Vec::new();
    for (configured_name, marketplace) in &configured_marketplaces {
        if marketplace_name.is_some_and(|name| configured_name != name) {
            continue;
        }
        if !marketplace.is_table() {
            issues.push(ConfiguredMarketplaceSnapshotIssue {
                marketplace_name: configured_name.clone(),
                path: PathBuf::from("<invalid config>"),
                message: "configured marketplace entry must be a table".to_string(),
            });
            continue;
        }
        if let Err(err) = validate_plugin_segment(configured_name, "marketplace name") {
            issues.push(ConfiguredMarketplaceSnapshotIssue {
                marketplace_name: configured_name.clone(),
                path: PathBuf::from("<invalid config>"),
                message: err.to_string(),
            });
            continue;
        }
        let Some(source_type) = configured_source_type(marketplace) else {
            continue;
        };
        let is_git = source_type == MarketplaceSourceType::Git;
        let Some(candidate_root) = configured_marketplace_candidate_root(
            configured_name,
            source_type,
            marketplace.get("source").and_then(toml::Value::as_str),
            &default_install_root,
        ) else {
            issues.push(ConfiguredMarketplaceSnapshotIssue {
                marketplace_name: configured_name.clone(),
                path: PathBuf::from("<invalid source>"),
                message: "configured local marketplace source is missing or empty".to_string(),
            });
            continue;
        };
        // A publication error is keyed by the candidate root and happens before
        // discovery can read the checkout identity or select a manifest.
        if let Ok(root) = AbsolutePathBuf::try_from(candidate_root.as_path())
            && load_errors.iter().any(|error| error.path == root)
        {
            listing_paths.push((configured_name.clone(), root));
            continue;
        }
        let Some(manifest_path) =
            observed_manifest(configured_name, marketplace, &candidate_root, is_git)
        else {
            continue;
        };
        match manifest_path {
            Some(path) => listing_paths.push((configured_name.clone(), path)),
            None => {
                if is_implicit_system_marketplace_root(configured_name, &candidate_root) {
                    continue;
                }
                issues.push(ConfiguredMarketplaceSnapshotIssue {
                    marketplace_name: configured_name.clone(),
                    path: candidate_root,
                    message: MARKETPLACE_MANIFEST_MISSING.to_string(),
                });
            }
        }
    }

    for error in load_errors {
        if let Some((configured_name, _)) = listing_paths
            .iter()
            .find(|(_, path)| path.as_path() == error.path.as_path())
        {
            issues.push(ConfiguredMarketplaceSnapshotIssue {
                marketplace_name: configured_name.clone(),
                path: error.path.to_path_buf(),
                message: error.message.clone(),
            });
        }
    }
    issues
}

fn is_implicit_system_marketplace_root(
    marketplace_name: &str,
    root: &Path,
) -> bool {
    if matches!(
        marketplace_name,
        OPENAI_BUNDLED_MARKETPLACE_NAME | OPENAI_BUNDLED_ALPHA_MARKETPLACE_NAME
    ) && path_ends_with(root, &[".tmp", "bundled-marketplaces", marketplace_name])
    {
        return true;
    }

    marketplace_name == OPENAI_PRIMARY_RUNTIME_MARKETPLACE_NAME
        && path_ends_with(
            root,
            &[
                "codex-runtimes",
                "codex-primary-runtime",
                "plugins",
                marketplace_name,
            ],
        )
}

fn path_ends_with(path: &Path, suffix: &[&str]) -> bool {
    let path_components = path
        .components()
        .map(|component| component.as_os_str().to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    path_components.as_slice().ends_with(
        &suffix
            .iter()
            .map(std::string::ToString::to_string)
            .collect::<Vec<_>>(),
    )
}
