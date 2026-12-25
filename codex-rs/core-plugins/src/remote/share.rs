//! Saving and deleting a plugin share.

use super::*;
use codex_http_client::RouteAwareClientPool;
use codex_login::CodexAuth;
use codex_utils_absolute_path::AbsolutePathBuf;
use http::StatusCode;
use std::io;
use std::path::Path;
use std::time::Duration;
use tracing::warn;

mod access;
mod checkout;
mod listing;
mod local_paths;
mod personal_marketplace;
mod upload;

// Keep the common immediate mapping visibility without making remote
// mutations wait indefinitely on best-effort local cache persistence.
const LOCAL_PATH_UPDATE_WAIT: Duration = Duration::from_millis(100);

pub use checkout::checkout_remote_plugin_share;
pub use checkout::share_path_mapping_failed;
pub use access::RemotePluginShareAccessPolicy;
pub use access::RemotePluginShareDiscoverability;
pub use access::RemotePluginSharePrincipal;
pub use access::RemotePluginSharePrincipalRole;
pub use access::RemotePluginSharePrincipalType;
pub use access::RemotePluginShareTarget;
pub use access::RemotePluginShareTargetRole;
pub use access::RemotePluginShareUpdateDiscoverability;
pub use access::RemotePluginShareUpdateTargetsResult;
pub use access::update_remote_plugin_share_targets;
pub use listing::list_remote_plugin_shares;
pub use local_paths::load_plugin_share_remote_ids_by_local_path;
use access::ensure_unlisted_workspace_target;
use upload::RemoteWorkspacePluginCreateRequest;
use upload::archive_filename;
use upload::archive_plugin_for_upload;
use upload::create_workspace_plugin_upload;
use upload::finalize_workspace_plugin_upload;
use upload::put_workspace_plugin_upload;
use upload::send_and_expect_status;

// Child modules log under this module's path, so existing log filters keep matching.
const LOG_TARGET: &str = module_path!();

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemotePluginShareSaveResult {
    pub remote_plugin_id: String,
    pub share_url: Option<String>,
}

pub async fn save_remote_plugin_share(
    config: &RemotePluginServiceConfig,
    auth: Option<&CodexAuth>,
    codex_home: &Path,
    plugin_path: &AbsolutePathBuf,
    remote_plugin_id: Option<&str>,
    access_policy: RemotePluginShareAccessPolicy,
) -> Result<RemotePluginShareSaveResult, RemotePluginCatalogError> {
    let auth = ensure_chatgpt_auth(auth)?;
    let client = &config.http_clients;
    save_remote_plugin_share_with_client(
        client,
        config,
        auth,
        codex_home,
        plugin_path,
        remote_plugin_id,
        access_policy,
    )
    .await
}

async fn save_remote_plugin_share_with_client(
    client: &RouteAwareClientPool,
    config: &RemotePluginServiceConfig,
    auth: &CodexAuth,
    codex_home: &Path,
    plugin_path: &AbsolutePathBuf,
    remote_plugin_id: Option<&str>,
    access_policy: RemotePluginShareAccessPolicy,
) -> Result<RemotePluginShareSaveResult, RemotePluginCatalogError> {
    let home = codex_home.to_path_buf();
    let path = plugin_path.clone();
    let owner = remote_plugin_id.map(str::to_owned);
    let mapping_check = tokio::task::spawn_blocking(move || {
        let paths = local_paths::load_plugin_share_local_paths(&home)?;
        local_paths::check_share_path_owner(&paths, &path, owner.as_deref())
    }).await;
    // Save/delete retain best-effort local metadata, except when an existing
    // association proves a different share already owns this path.
    if let Ok(Err(error)) = mapping_check
        && error.kind() == io::ErrorKind::AlreadyExists
    {
        return Err(RemotePluginCatalogError::UnexpectedResponse(error.to_string()));
    }
    let finalize_url = if let Some(remote_plugin_id) = remote_plugin_id {
        remote_plugin_service_url(
            config,
            &["public", "plugins", "workspace", remote_plugin_id],
        )?
    } else {
        remote_plugin_service_url(config, &["public", "plugins", "workspace"])?
    };
    let share_targets = access_policy.share_targets;
    let share_targets =
        ensure_unlisted_workspace_target(auth, access_policy.discoverability, share_targets)?;
    let plugin_path_for_archive = plugin_path.as_path().to_path_buf();
    let (filename, archive_bytes) = tokio::task::spawn_blocking(move || {
        let filename = archive_filename(&plugin_path_for_archive)?;
        let archive_bytes = archive_plugin_for_upload(&plugin_path_for_archive)?;
        Ok::<_, RemotePluginCatalogError>((filename, archive_bytes))
    })
    .await
    .map_err(RemotePluginCatalogError::ArchiveJoin)??;
    let upload = create_workspace_plugin_upload(
        client,
        config,
        auth,
        &filename,
        archive_bytes.len(),
        remote_plugin_id,
    )
    .await?;
    let etag = upload
        .etag
        .ok_or(RemotePluginCatalogError::MissingUploadEtag)?;
    put_workspace_plugin_upload(client, &upload.upload_url, archive_bytes).await?;
    let response = finalize_workspace_plugin_upload(
        client,
        auth,
        &finalize_url,
        RemoteWorkspacePluginCreateRequest {
            file_id: upload.file_id,
            etag,
            discoverability: access_policy.discoverability,
            share_targets,
        },
    )
    .await?;
    if response.plugin_id.is_empty() {
        return Err(RemotePluginCatalogError::UnexpectedResponse(
            "workspace plugin create response did not include a plugin id".to_string(),
        ));
    }

    let mapping_update = local_paths::enqueue_plugin_share_local_path_update(
        codex_home,
        response.plugin_id.clone(),
        Some(plugin_path.clone()),
    );
    if let Ok(Ok(Err(error))) = tokio::time::timeout(LOCAL_PATH_UPDATE_WAIT, mapping_update).await
        && error.kind() == io::ErrorKind::AlreadyExists
    {
        warn!(remote_plugin_id = response.plugin_id, "remote share saved without an ambiguous local association: {error}");
    }

    Ok(RemotePluginShareSaveResult {
        remote_plugin_id: response.plugin_id,
        share_url: response.share_url,
    })
}

pub async fn delete_remote_plugin_share(
    config: &RemotePluginServiceConfig,
    auth: Option<&CodexAuth>,
    codex_home: &Path,
    remote_plugin_id: &str,
) -> Result<(), RemotePluginCatalogError> {
    let auth = ensure_chatgpt_auth(auth)?;
    let url = remote_plugin_service_url(
        config,
        &["public", "plugins", "workspace", remote_plugin_id],
    )?;
    let client = &config.http_clients;
    let request = authenticated_request(client.delete(&url), auth);
    send_and_expect_status(request, Some(&url), &[StatusCode::NO_CONTENT]).await?;
    let mapping_update = local_paths::enqueue_plugin_share_local_path_update(
        codex_home,
        remote_plugin_id.to_string(),
        /*local_plugin_path*/ None,
    );
    let _ = tokio::time::timeout(LOCAL_PATH_UPDATE_WAIT, mapping_update).await;
    Ok(())
}
