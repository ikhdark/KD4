//! Which marketplaces are configured and where each is installed.

pub(crate) mod metadata;
mod publication;

use std::path::Path;
use std::path::PathBuf;

use codex_config::ConfigLayerStack;
use codex_plugin::validate_plugin_segment;
use tracing::warn;

use crate::marketplace_policy::project_effective_user_config;
pub(crate) use metadata::configured_marketplace_source_identity;
pub(crate) use metadata::marketplace_source_identity;
pub(crate) use publication::MarketplacePublicationReadBudget;
pub(crate) use publication::lock_marketplace_publication;
pub(crate) use publication::lock_marketplace_publication_for_detail;
pub(crate) use publication::marketplace_operation_unavailable;
pub(crate) use publication::marketplace_publication_not_locked;
pub(crate) use publication::try_lock_marketplace_operation;
pub(crate) use publication::with_marketplace_publication_read;

pub const INSTALLED_MARKETPLACES_DIR: &str = ".tmp/marketplaces";

pub fn marketplace_install_root(codex_home: &Path) -> PathBuf {
    codex_home.join(INSTALLED_MARKETPLACES_DIR)
}

pub(crate) fn configured_marketplace_entries(
    config_layer_stack: &ConfigLayerStack,
    codex_home: &Path,
) -> Vec<(String, toml::Value)> {
    let user_config = project_effective_user_config(config_layer_stack, codex_home);
    let Some(marketplaces_value) = user_config.get("marketplaces") else {
        return Vec::new();
    };
    let Some(marketplaces) = marketplaces_value.as_table() else {
        warn!("invalid marketplaces config: expected table");
        return Vec::new();
    };
    marketplaces
        .iter()
        .filter_map(|(marketplace_name, marketplace)| {
            if !marketplace.is_table() {
                warn!(
                    marketplace_name,
                    "ignoring invalid configured marketplace entry"
                );
                return None;
            }
            if let Err(err) = validate_plugin_segment(marketplace_name, "marketplace name") {
                warn!(
                    marketplace_name,
                    error = %err,
                    "ignoring invalid configured marketplace name"
                );
                return None;
            }
            Some((marketplace_name.clone(), marketplace.clone()))
        })
        .collect()
}

pub fn resolve_configured_marketplace_root(
    marketplace_name: &str,
    marketplace: &toml::Value,
    default_install_root: &Path,
) -> Option<PathBuf> {
    match marketplace.get("source_type").and_then(toml::Value::as_str) {
        Some("local") => marketplace.get("source").and_then(toml::Value::as_str)
            .filter(|source| !source.is_empty()).map(PathBuf::from),
        Some("git") => {
            let root = default_install_root.join(marketplace_name);
            let expected = configured_marketplace_source_identity(marketplace_name, marketplace).ok()?;
            (metadata::installed_marketplace_source_identity(&root).ok().flatten().as_ref()
                == Some(&expected)).then_some(root)
        }
        // Name-only legacy installs have no evidence of their configured source.
        // Re-adding/upgrading re-materializes them and writes the owning metadata.
        _ => None,
    }
}
