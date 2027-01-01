use crate::installed_marketplaces::base_user_config;
use crate::installed_marketplaces::configured_plugins_of_marketplace;
use crate::installed_marketplaces::lock_marketplace_publication;
use crate::installed_marketplaces::marketplace_operation_unavailable;
use crate::installed_marketplaces::marketplace_publication_not_locked;
use crate::installed_marketplaces::marketplace_install_root;
use crate::installed_marketplaces::resolve_configured_marketplace_root;
use crate::manager::PluginUninstallError;
use crate::manager::uninstall_configured_plugin;
use crate::marketplace_policy::client_manages_marketplace;
use crate::marketplace_upgrade::ConfigLayerReload;
use crate::store::PluginStore;
use codex_config::CONFIG_TOML_FILE;
use codex_config::ConfigLayerSource;
use codex_config::ConfigLayerStack;
use codex_config::RemoveMarketplaceConfigOutcome;
use codex_config::format_config_layer_source;
use codex_config::remove_user_marketplace_config;
use codex_plugin::validate_plugin_segment;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_absolute_path::paths_match_after_normalization;
use std::fs;
use std::path::Path;
use std::path::PathBuf;
use tempfile::Builder;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MarketplaceRemoveRequest {
    pub marketplace_name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MarketplaceRemoveOutcome {
    pub marketplace_name: String,
    pub removed_installed_root: Option<AbsolutePathBuf>,
    /// Plugins of the marketplace that were uninstalled with it.
    pub uninstalled_plugins: Vec<String>,
    /// Plugins that could not be uninstalled, with the reason.
    pub kept_plugins: Vec<(String, String)>,
}

#[derive(Debug, thiserror::Error)]
pub enum MarketplaceRemoveError {
    #[error("{0}")]
    InvalidRequest(String),
    #[error("{0}")]
    Internal(String),
}

pub async fn remove_marketplace(
    codex_home: PathBuf,
    reload_config: ConfigLayerReload,
    request: MarketplaceRemoveRequest,
) -> Result<MarketplaceRemoveOutcome, MarketplaceRemoveError> {
    tokio::task::spawn_blocking(move || {
        remove_marketplace_sync(codex_home.as_path(), &reload_config, request)
    })
        .await
        .map_err(|err| {
            MarketplaceRemoveError::Internal(format!("failed to remove marketplace: {err}"))
        })?
}

fn remove_marketplace_sync(
    codex_home: &Path,
    reload_config: &ConfigLayerReload,
    request: MarketplaceRemoveRequest,
) -> Result<MarketplaceRemoveOutcome, MarketplaceRemoveError> {
    let base_config = base_user_config(codex_home).map_err(MarketplaceRemoveError::Internal)?;
    let marketplace_name = configured_spelling(&base_config, request.marketplace_name);
    validate_plugin_segment(&marketplace_name, "marketplace name")
        .map_err(MarketplaceRemoveError::InvalidRequest)?;
    let operation = crate::installed_marketplaces::lock_marketplace_operation(codex_home, &marketplace_name)
        .map_err(|err| MarketplaceRemoveError::Internal(marketplace_operation_unavailable(err)))?;

    let reload_layers = || reload_config().map_err(|err| MarketplaceRemoveError::Internal(
        format!("failed to reload config while removing marketplace: {err}"),
    ));
    ensure_no_other_layer_references(codex_home, &reload_layers()?, &marketplace_name)?;

    let install_root = marketplace_install_root(codex_home);
    let destination = install_root.join(&marketplace_name);
    // Declare the fence before the staged root so rollback runs while it is held.
    let publication = lock_marketplace_publication(&install_root, &marketplace_name).map_err(|err| {
        MarketplaceRemoveError::Internal(marketplace_publication_not_locked(err))
    })?;
    let staged_root = stage_marketplace_root(&destination)?;
    let removed_installed_root = staged_root.removed_root().cloned();
    ensure_no_other_layer_references(codex_home, &reload_layers()?, &marketplace_name)?;
    let config_outcome =
        remove_user_marketplace_config(codex_home, &marketplace_name).map_err(|err| {
            MarketplaceRemoveError::Internal(format!(
                "failed to remove marketplace '{marketplace_name}' from user config.toml: {err}"
            ))
        })?;
    if let RemoveMarketplaceConfigOutcome::NameCaseMismatch { configured_name } = &config_outcome {
        return Err(MarketplaceRemoveError::InvalidRequest(format!(
            "marketplace `{marketplace_name}` does not match configured marketplace `{configured_name}` exactly"
        )));
    }

    let removed_config = config_outcome == RemoveMarketplaceConfigOutcome::Removed;

    if removed_installed_root.is_none() && !removed_config {
        return Err(MarketplaceRemoveError::InvalidRequest(format!(
            "marketplace `{marketplace_name}` is not configured or installed"
        )));
    }

    if let Err(err) = reload_layers().and_then(|layers| {
        ensure_no_other_layer_references(codex_home, &layers, &marketplace_name)
    }) {
        // A new layer may own the snapshot, or we may be unable to check.
        // The base removal succeeded, but the staged root must be restored.
        if removed_config {
            return Ok(MarketplaceRemoveOutcome {
                marketplace_name,
                removed_installed_root: None,
                uninstalled_plugins: Vec::new(),
                kept_plugins: Vec::new(),
            });
        }
        return Err(err);
    }
    let retired_dir = staged_root.commit();
    drop(publication);
    drop(operation);
    if let Some(retired_dir) = retired_dir {
        // Logical removal is complete. Dispose of only the private retired
        // directory, independently of the caller and later same-name operations.
        drop(tokio::task::spawn_blocking(move || {
            let path = retired_dir.path().to_path_buf();
            if let Err(err) = retired_dir.close() {
                tracing::warn!(path = %path.display(), error = %err, "failed to dispose of retired marketplace");
            }
        }));
    }

    let (uninstalled_plugins, kept_plugins) =
        uninstall_marketplace_plugins(codex_home, &base_config, &marketplace_name);
    Ok(MarketplaceRemoveOutcome {
        marketplace_name,
        removed_installed_root,
        uninstalled_plugins,
        kept_plugins,
    })
}

/// The name as the base user config spells it, if exactly one entry differs by case only.
fn configured_spelling(base_config: &toml::Table, requested: String) -> String {
    let Some(marketplaces) = base_config.get("marketplaces").and_then(toml::Value::as_table) else {
        return requested;
    };
    if marketplaces.contains_key(&requested) {
        return requested;
    }
    let mut similar = marketplaces.keys().filter(|name| name.eq_ignore_ascii_case(&requested));
    match (similar.next(), similar.next()) {
        (Some(name), None) => name.clone(),
        _ => requested,
    }
}

/// Without its marketplace a plugin would keep running but appear in no list. The
/// client replaces its own marketplaces during an update, so their plugins stay.
fn uninstall_marketplace_plugins(
    codex_home: &Path,
    base_config: &toml::Table,
    marketplace_name: &str,
) -> (Vec<String>, Vec<(String, String)>) {
    let (mut uninstalled, mut kept) = (Vec::new(), Vec::new());
    let removable = base_config
        .get("marketplaces")
        .and_then(|marketplaces| marketplaces.get(marketplace_name))
        .is_some_and(|marketplace| !client_manages_marketplace(codex_home, marketplace));
    if !removable {
        return (uninstalled, kept);
    }
    for plugin_id in configured_plugins_of_marketplace(base_config, marketplace_name) {
        let result = PluginStore::try_new(codex_home.to_path_buf())
            .map_err(PluginUninstallError::from)
            .and_then(|store| uninstall_configured_plugin(&store, codex_home, &plugin_id));
        match result {
            Ok(_retired) => uninstalled.push(plugin_id.as_key()),
            Err(err) => {
                tracing::warn!(plugin = %plugin_id.as_key(), error = %err, "failed to uninstall a plugin of a removed marketplace");
                kept.push((plugin_id.as_key(), err.to_string()));
            }
        }
    }
    (uninstalled, kept)
}

fn ensure_no_other_layer_references(
    codex_home: &Path,
    config_layer_stack: &ConfigLayerStack,
    marketplace_name: &str,
) -> Result<(), MarketplaceRemoveError> {
    // This command edits only the base user config. Do not remove a shared snapshot
    // while a profile, project, system, or session layer still references its name.
    let user_config_file = AbsolutePathBuf::resolve_path_against_base(CONFIG_TOML_FILE, codex_home);
    let install_root = marketplace_install_root(codex_home);
    let destination = install_root.join(marketplace_name);
    if let Some(layer) = config_layer_stack.layers_high_to_low().into_iter().find(|layer| {
        let is_base_user = matches!(
            &layer.name,
            ConfigLayerSource::User { file, profile: None } if file == &user_config_file
        );
        layer.config.get("marketplaces").and_then(toml::Value::as_table)
            .is_some_and(|marketplaces| marketplaces.iter().any(|(name, marketplace)| {
                let same_name = name.eq_ignore_ascii_case(marketplace_name);
                if is_base_user && same_name { return false; }
                same_name || resolve_configured_marketplace_root(name, marketplace, &install_root)
                    .is_some_and(|root| paths_match_after_normalization(root, &destination))
            }))
    }) {
        let source = format_config_layer_source(&layer.name, CONFIG_TOML_FILE);
        return Err(MarketplaceRemoveError::InvalidRequest(format!(
            "marketplace `{marketplace_name}` is configured in {source}; remove it from that configuration source instead"
        )));
    }
    Ok(())
}

struct StagedMarketplaceRoot {
    original_root: PathBuf,
    staged_root: Option<PathBuf>,
    removed_root: Option<AbsolutePathBuf>,
    staging_dir: Option<tempfile::TempDir>,
    committed: bool,
}

impl StagedMarketplaceRoot {
    fn removed_root(&self) -> Option<&AbsolutePathBuf> {
        self.removed_root.as_ref()
    }

    fn commit(mut self) -> Option<tempfile::TempDir> {
        self.committed = true;
        self.staging_dir.take()
    }
}

impl Drop for StagedMarketplaceRoot {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        let Some(staged_root) = self.staged_root.as_ref() else {
            return;
        };
        if let Err(err) = fs::rename(staged_root, &self.original_root) {
            let preserved_at = self.staging_dir.take().map(tempfile::TempDir::keep);
            tracing::error!(
                "failed to restore marketplace root {} after config update failure: {err}; staged files preserved at {}",
                self.original_root.display(),
                preserved_at.as_deref().map_or_else(
                    || "<unknown>".to_string(),
                    |path| path.display().to_string()
                )
            );
        }
    }
}

fn stage_marketplace_root(root: &Path) -> Result<StagedMarketplaceRoot, MarketplaceRemoveError> {
    match fs::symlink_metadata(root) {
        Ok(_) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok(StagedMarketplaceRoot {
                original_root: root.to_path_buf(),
                staged_root: None,
                removed_root: None,
                staging_dir: None,
                committed: false,
            });
        }
        Err(err) => {
            return Err(MarketplaceRemoveError::Internal(format!(
                "failed to inspect installed marketplace root {}: {err}",
                root.display()
            )));
        }
    }

    let removed_root = AbsolutePathBuf::try_from(root.to_path_buf()).map_err(|err| {
        MarketplaceRemoveError::Internal(format!(
            "failed to resolve installed marketplace root {}: {err}",
            root.display()
        ))
    })?;
    let parent = root.parent().ok_or_else(|| {
        MarketplaceRemoveError::Internal(format!(
            "installed marketplace root has no parent: {}",
            root.display()
        ))
    })?;
    let staging_dir = Builder::new()
        .prefix("marketplace-remove-")
        .tempdir_in(parent)
        .map_err(|err| {
            MarketplaceRemoveError::Internal(format!(
                "failed to create marketplace removal staging directory in {}: {err}",
                parent.display()
            ))
        })?;
    let staged_root = staging_dir.path().join("removed-marketplace-root");
    fs::rename(root, &staged_root).map_err(|err| {
        MarketplaceRemoveError::Internal(format!(
            "failed to stage installed marketplace root {} for removal: {err}",
            root.display()
        ))
    })?;
    Ok(StagedMarketplaceRoot {
        original_root: root.to_path_buf(),
        staged_root: Some(staged_root),
        removed_root: Some(removed_root),
        staging_dir: Some(staging_dir),
        committed: false,
    })
}
