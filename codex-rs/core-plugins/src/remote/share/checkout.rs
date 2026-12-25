//! Checking out a shared plugin into an editable directory.

use super::super::REMOTE_WORKSPACE_SHARED_WITH_ME_MARKETPLACE_NAME;
use super::super::REMOTE_WORKSPACE_SHARED_WITH_ME_PRIVATE_MARKETPLACE_NAME;
use super::super::REMOTE_WORKSPACE_SHARED_WITH_ME_UNLISTED_MARKETPLACE_NAME;
use super::super::RemotePluginCatalogError;
use super::super::RemotePluginServiceConfig;
use super::local_paths;
use codex_login::CodexAuth;
use codex_plugin::PluginId;
use codex_plugin::validate_plugin_segment;
use codex_utils_absolute_path::AbsolutePathBuf;
use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::Path;
use crate::remote::share::personal_marketplace::ensure_path_can_be_listed_in_personal_marketplace;
use crate::remote::share::personal_marketplace::preflight_personal_marketplace;
use crate::remote::share::personal_marketplace::update_personal_marketplace;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemotePluginShareCheckoutResult {
    pub remote_plugin_id: String,
    pub plugin_id: String,
    pub plugin_name: String,
    pub plugin_path: AbsolutePathBuf,
    pub marketplace_name: String,
    pub marketplace_path: AbsolutePathBuf,
    pub remote_version: Option<String>,
}

pub async fn checkout_remote_plugin_share(
    config: &RemotePluginServiceConfig,
    auth: Option<&CodexAuth>,
    codex_home: &Path,
    remote_plugin_id: &str,
) -> Result<RemotePluginShareCheckoutResult, RemotePluginCatalogError> {
    let detail = super::super::fetch_remote_plugin_detail_with_download_urls(
        config,
        auth,
        REMOTE_WORKSPACE_SHARED_WITH_ME_PRIVATE_MARKETPLACE_NAME,
        remote_plugin_id,
    )
    .await?;
    let plugin_name = detail.summary.name.clone();
    let remote_version = detail.release_version.clone();
    validate_plugin_segment(&plugin_name, "plugin name").map_err(|reason| {
        RemotePluginCatalogError::UnexpectedResponse(format!(
            "remote plugin `{remote_plugin_id}` returned invalid plugin name: {reason}"
        ))
    })?;
    if !is_checkout_supported_share_marketplace(&detail.marketplace_name)
        || detail.summary.share_context.is_none()
    {
        return Err(RemotePluginCatalogError::PluginShareCheckoutNotAvailable {
            remote_plugin_id: remote_plugin_id.to_string(),
        });
    }

    if let Some(mapping_updates) =
        local_paths::fence_pending_plugin_share_local_path_updates(codex_home)
    {
        let _ = mapping_updates.await;
    }
    let codex_home = codex_home.to_path_buf();
    let remote_plugin_id = remote_plugin_id.to_string();
    let checkout_inputs = (
        codex_home.clone(),
        plugin_name.clone(),
        remote_plugin_id.clone(),
    );
    let (home, local_plugin_path, bundle, detail) = tokio::task::spawn_blocking(move || {
        let (codex_home, plugin_name, remote_plugin_id) = checkout_inputs;
        let home = crate::marketplace::home_dir().ok_or_else(|| {
            RemotePluginCatalogError::UnexpectedResponse(
                "could not determine home directory for personal plugin marketplace".to_string(),
            )
        })?;
        let home = AbsolutePathBuf::try_from(home).map_err(|err| {
            RemotePluginCatalogError::UnexpectedResponse(format!(
                "failed to resolve home directory for personal plugin marketplace: {err}"
            ))
        })?;

        let local_paths = load_share_local_paths_for_checkout(&codex_home)?;
        let (local_plugin_path, already_checked_out) = editable_plugin_path_for_checkout(
            &home,
            &plugin_name,
            &remote_plugin_id,
            &local_paths,
        )?;
        let bundle = if already_checked_out {
            None
        } else {
            let bundle = crate::remote_bundle::validate_remote_plugin_bundle(
                &remote_plugin_id,
                &detail.marketplace_name,
                &plugin_name,
                detail.release_version.as_deref(),
                detail.bundle_download_url.as_deref(),
                /*app_manifest*/ None,
            )
            .map_err(|err| {
                RemotePluginCatalogError::UnexpectedResponse(format!(
                    "failed to prepare remote plugin bundle checkout: {err}"
                ))
            })?;
            Some(bundle)
        };
        if bundle.is_some() {
            preflight_personal_marketplace(&home, &plugin_name, &local_plugin_path)?;
        }
        Ok::<_, RemotePluginCatalogError>((home, local_plugin_path, bundle, detail))
    })
    .await
    .map_err(|err| {
        RemotePluginCatalogError::UnexpectedResponse(format!(
            "failed to join plugin share checkout preparation task: {err}"
        ))
    })??;

    let checkout_path = local_plugin_path.clone();
    let finalize_checkout = move |created_checkout_path: bool| {
        let marketplace = match update_personal_marketplace(
            &home,
            &plugin_name,
            &local_plugin_path,
            detail.summary.install_policy,
            detail.summary.auth_policy,
            detail
                .summary
                .interface
                .as_ref()
                .and_then(|interface| interface.category.clone()),
        ) {
            Ok(marketplace) => marketplace,
            Err(err) => {
                return Err(clean_up_created_checkout_path(
                    created_checkout_path,
                    &local_plugin_path,
                    err,
                ));
            }
        };

        // Enqueue inside the blocking finalizer so an admitted checkout
        // still registers its mapping if the async caller is cancelled.
        let mapping_update = local_paths::enqueue_plugin_share_local_path_update(
            &codex_home,
            remote_plugin_id.clone(),
            Some(local_plugin_path.clone()),
        );

        let plugin_id = PluginId::new(plugin_name.clone(), marketplace.name.clone())
            .map_err(|err| {
                RemotePluginCatalogError::UnexpectedResponse(format!(
                    "failed to build checked out plugin id: {err}"
                ))
            })?
            .as_key();

        Ok((
            RemotePluginShareCheckoutResult {
                remote_plugin_id,
                plugin_id,
                plugin_name,
                plugin_path: local_plugin_path,
                marketplace_name: marketplace.name,
                marketplace_path: marketplace.path,
                remote_version,
            },
            mapping_update,
        ))
    };

    let finalized = if let Some(bundle) = bundle {
        crate::remote_bundle::download_and_extract_remote_plugin_bundle_to_path(
            bundle,
            checkout_path,
            &config.http_clients,
            move |_| finalize_checkout(true),
        )
        .await
        .map_err(|err| {
            RemotePluginCatalogError::UnexpectedResponse(format!(
                "failed to check out remote plugin bundle: {err}"
            ))
        })?
    } else {
        tokio::task::spawn_blocking(move || finalize_checkout(false))
            .await
            .map_err(|err| {
                RemotePluginCatalogError::UnexpectedResponse(format!(
                    "failed to join plugin share checkout finalization task: {err}"
                ))
            })?
    };
    let (checkout, mapping_update) = finalized?;
    let mapping_error = |reason| RemotePluginCatalogError::UnexpectedResponse(format!(
        "plugin checkout was published at {}, but its ownership mapping is unconfirmed: {reason}. Preserve that directory and its edits.",
        checkout.plugin_path.display(),
    ));
    mapping_update.await
        .map_err(|error| mapping_error(error.to_string()))?
        .map_err(|error| mapping_error(error.to_string()))?;
    Ok(checkout)
}

fn is_checkout_supported_share_marketplace(marketplace_name: &str) -> bool {
    matches!(
        marketplace_name,
        REMOTE_WORKSPACE_SHARED_WITH_ME_MARKETPLACE_NAME
            | REMOTE_WORKSPACE_SHARED_WITH_ME_PRIVATE_MARKETPLACE_NAME
            | REMOTE_WORKSPACE_SHARED_WITH_ME_UNLISTED_MARKETPLACE_NAME
    )
}

pub fn share_path_mapping_failed(err: &impl std::fmt::Display) -> String {
    format!("failed to load plugin share local path mapping: {err}")
}

fn load_share_local_paths_for_checkout(
    codex_home: &Path,
) -> Result<BTreeMap<String, AbsolutePathBuf>, RemotePluginCatalogError> {
    match local_paths::load_plugin_share_local_paths(codex_home) {
        Ok(paths) => Ok(paths),
        Err(err) if err.kind() == io::ErrorKind::InvalidData => Ok(BTreeMap::new()),
        Err(err) => Err(RemotePluginCatalogError::UnexpectedResponse(share_path_mapping_failed(&err))),
    }
}

fn editable_plugin_path_for_checkout(
    home: &AbsolutePathBuf,
    plugin_name: &str,
    remote_plugin_id: &str,
    local_paths: &BTreeMap<String, AbsolutePathBuf>,
) -> Result<(AbsolutePathBuf, bool), RemotePluginCatalogError> {
    if let Some(existing_path) = local_paths.get(remote_plugin_id)
        && existing_path.as_path().exists()
    {
        ensure_path_can_be_listed_in_personal_marketplace(home, existing_path)?;
        if !existing_path.as_path().is_dir()
            || crate::manifest::load_plugin_manifest(existing_path.as_path())
                .is_none_or(|manifest| manifest.name != plugin_name)
        {
            return Err(RemotePluginCatalogError::InvalidPluginPath {
                path: existing_path.to_path_buf(),
                reason:
                    "existing checkout must contain a valid plugin manifest with the expected name"
                        .to_string(),
            });
        }
        return Ok((existing_path.clone(), true));
    }

    let local_plugin_path = local_paths
        .get(remote_plugin_id)
        .cloned()
        .unwrap_or_else(|| home.join("plugins").join(plugin_name));
    ensure_path_can_be_listed_in_personal_marketplace(home, &local_plugin_path)?;

    if local_plugin_path.as_path().exists() {
        return Err(RemotePluginCatalogError::InvalidPluginPath {
            path: local_plugin_path.to_path_buf(),
            reason: format!(
                "cannot check out remote plugin `{remote_plugin_id}` because the local plugin path already exists"
            ),
        });
    }

    Ok((local_plugin_path, false))
}

fn clean_up_created_checkout_path(
    created_checkout_path: bool,
    local_plugin_path: &AbsolutePathBuf,
    original_err: RemotePluginCatalogError,
) -> RemotePluginCatalogError {
    if !created_checkout_path {
        return original_err;
    }

    match remove_created_checkout_path(local_plugin_path) {
        Ok(()) => original_err,
        Err(cleanup_err) => RemotePluginCatalogError::UnexpectedResponse(format!(
            "{original_err}; additionally failed to clean up checked out plugin path `{}`: {cleanup_err}",
            local_plugin_path.display()
        )),
    }
}

fn remove_created_checkout_path(local_plugin_path: &AbsolutePathBuf) -> io::Result<()> {
    if local_plugin_path.as_path().is_dir() {
        fs::remove_dir_all(local_plugin_path.as_path())
    } else {
        fs::remove_file(local_plugin_path.as_path())
    }
}
