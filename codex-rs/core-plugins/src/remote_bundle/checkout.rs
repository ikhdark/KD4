//! Owns unpacking a bundle into a directory the user will edit.

use std::fs;
use std::io;
use std::path::Path;

use codex_http_client::RouteAwareClientPool;
use codex_utils_absolute_path::AbsolutePathBuf;

use super::RemotePluginBundleInstallError;
use super::ValidatedRemotePluginBundle;
use super::download::REMOTE_PLUGIN_BUNDLE_MAX_DOWNLOAD_BYTES;
use super::download::download_remote_plugin_bundle_with_limit;
use super::extract_plugin_bundle_tar_gz;
use super::find_extracted_plugin_root;

pub(crate) async fn download_and_extract_remote_plugin_bundle_to_path<T>(
    bundle: ValidatedRemotePluginBundle,
    destination: AbsolutePathBuf,
    http_clients: &RouteAwareClientPool,
    finalize: impl FnOnce(AbsolutePathBuf) -> T + Send + 'static,
) -> Result<T, RemotePluginBundleInstallError>
where
    T: Send + 'static,
{
    let checkout_destination = destination.clone();
    let extract_dir = tokio::task::spawn_blocking(move || stage_plugin_checkout(&checkout_destination))
        .await
        .map_err(|err| {
            RemotePluginBundleInstallError::InvalidBundle(format!(
                "failed to join plugin checkout preparation task: {err}"
            ))
        })??;
    let bundle_bytes = download_remote_plugin_bundle_with_limit(
        &bundle.bundle_download_url,
        /*max_bytes*/ REMOTE_PLUGIN_BUNDLE_MAX_DOWNLOAD_BYTES,
        http_clients,
    )
    .await?;
    // Keep the download cancellable, but once extraction is admitted its owner must also
    // finish local registration even if the caller stops observing the blocking task.
    tokio::task::spawn_blocking(move || {
        let destination =
            extract_remote_plugin_bundle_to_path(bundle, bundle_bytes, destination, extract_dir)?;
        Ok(finalize(destination))
    })
    .await
    .map_err(|err| {
        RemotePluginBundleInstallError::InvalidBundle(format!(
            "failed to join remote plugin bundle extraction and finalization task: {err}"
        ))
    })?
}

fn stage_plugin_checkout(
    destination: &AbsolutePathBuf,
) -> Result<tempfile::TempDir, RemotePluginBundleInstallError> {
    match fs::symlink_metadata(destination.as_path()) {
        Ok(_) => {
            return Err(RemotePluginBundleInstallError::InvalidBundle(format!(
                "plugin checkout destination already exists: {}",
                destination.display()
            )));
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => {
            return Err(RemotePluginBundleInstallError::io(
                "failed to inspect plugin checkout destination",
                err,
            ));
        }
    }

    let parent = destination.as_path().parent().ok_or_else(|| {
        RemotePluginBundleInstallError::InvalidBundle(format!(
            "plugin checkout destination has no parent: {}",
            destination.display()
        ))
    })?;
    fs::create_dir_all(parent).map_err(|source| {
        RemotePluginBundleInstallError::io("failed to create plugin checkout directory", source)
    })?;

    tempfile::Builder::new()
        .prefix("remote-plugin-checkout-")
        .tempdir_in(parent)
        .map_err(|source| {
            RemotePluginBundleInstallError::io(
                "failed to create remote plugin bundle extraction directory",
                source,
            )
        })
}

fn extract_remote_plugin_bundle_to_path(
    bundle: ValidatedRemotePluginBundle,
    bundle_bytes: Vec<u8>,
    destination: AbsolutePathBuf,
    extract_dir: tempfile::TempDir,
) -> Result<AbsolutePathBuf, RemotePluginBundleInstallError> {
    extract_plugin_bundle_tar_gz(&bundle_bytes, extract_dir.path())?;
    let plugin_root = find_extracted_plugin_root(extract_dir.path())?;
    let manifest = crate::manifest::load_plugin_manifest(&plugin_root).ok_or_else(|| {
        RemotePluginBundleInstallError::InvalidBundle(
            "remote plugin bundle did not contain a valid plugin.json".to_string(),
        )
    })?;
    if manifest.name != bundle.plugin_id.plugin_name() {
        return Err(RemotePluginBundleInstallError::InvalidBundle(format!(
            "plugin.json name `{}` does not match remote plugin name `{}`",
            manifest.name,
            bundle.plugin_id.plugin_name()
        )));
    }

    publish_checkout_noreplace(extract_dir.path(), destination.as_path()).map_err(|source| {
        RemotePluginBundleInstallError::io(
            "failed to activate checked out plugin directory",
            source,
        )
    })?;
    // Publication moved the staging directory; don't clean up its old pathname.
    let _ = extract_dir.keep();
    Ok(destination)
}

#[cfg(windows)]
fn publish_checkout_noreplace(source: &Path, destination: &Path) -> io::Result<()> {
    // Windows directory rename cannot replace an existing destination directory or file.
    fs::rename(source, destination)
}

#[cfg(not(windows))]
fn publish_checkout_noreplace(_source: &Path, _destination: &Path) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "this platform does not support no-replace plugin checkout publication",
    ))
}
