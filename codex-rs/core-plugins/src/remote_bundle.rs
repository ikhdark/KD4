//! Installing a validated remote bundle into the plugin store.

mod download;
mod release_metadata;

use crate::plugin_bundle_archive::PluginBundleUnpackError;
use crate::plugin_bundle_archive::unpack_plugin_bundle_tar_gz;
use crate::store::PluginInstallResult;
use crate::store::PluginStore;
use crate::store::PluginStoreError;
use crate::store::error_context_sub_error_type;
use crate::store::validate_plugin_version_segment;
use codex_http_client::RouteAwareClientPool;
use codex_plugin::PluginId;
use codex_plugin::PluginIdError;
use codex_plugin::find_plugin_manifest_path;
use codex_utils_absolute_path::AbsolutePathBuf;
use http::StatusCode;
use serde_json::Value as JsonValue;
use std::fmt;
use std::fs;
use std::io;
use std::path::Path;
use std::path::PathBuf;
use url::Url;
pub(crate) use download::is_allowed_bundle_download_url;
pub(crate) use download::safe_bundle_url;
use download::download_remote_plugin_bundle;
use release_metadata::prepare_extracted_remote_plugin_root;

const EXTRACTION_DIRECTORY_NOT_CREATED: &str = "failed to create remote plugin bundle extraction directory";
const BUNDLE_MANIFEST_INVALID: &str = "remote plugin bundle did not contain a valid plugin.json";

const REMOTE_PLUGIN_BUNDLE_MAX_EXTRACTED_BYTES: u64 = 512 * 1024 * 1024;
const REMOTE_PLUGIN_INSTALL_STAGING_DIR: &str = "plugins/.remote-plugin-install-staging";

#[derive(Clone)]
pub struct ValidatedRemotePluginBundle {
    pub plugin_id: PluginId,
    pub plugin_version: String,
    remote_plugin_id: String,
    app_manifest: Option<JsonValue>,
    bundle_download_url: String,
}

impl fmt::Debug for ValidatedRemotePluginBundle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ValidatedRemotePluginBundle")
            .field("plugin_id", &self.plugin_id)
            .field("plugin_version", &self.plugin_version)
            .field("remote_plugin_id", &self.remote_plugin_id)
            .field("app_manifest", &"[omitted]")
            .field(
                "bundle_download_url",
                &safe_bundle_url(&self.bundle_download_url),
            )
            .finish()
    }
}

#[derive(Debug, thiserror::Error)]
pub enum RemotePluginBundleInstallError {
    #[error("failed to build remote plugin bundle HTTP client: {0}")]
    HttpClient(#[from] codex_login::BuildLoginHttpClientError),

    #[error("backend did not return a release version for remote plugin `{remote_plugin_id}`")]
    MissingReleaseVersion { remote_plugin_id: String },

    #[error(
        "backend returned an invalid release version for remote plugin `{remote_plugin_id}`: {message}"
    )]
    InvalidReleaseVersion {
        remote_plugin_id: String,
        message: String,
    },

    #[error("backend did not return a download URL for remote plugin `{remote_plugin_id}`")]
    MissingBundleDownloadUrl { remote_plugin_id: String },

    #[error(
        "backend returned an invalid download URL for remote plugin `{remote_plugin_id}`: {url}"
    )]
    InvalidBundleDownloadUrl {
        remote_plugin_id: String,
        url: String,
        #[source]
        source: url::ParseError,
    },

    #[error(
        "backend returned an unsupported download URL scheme for remote plugin `{remote_plugin_id}`: {scheme}"
    )]
    UnsupportedBundleDownloadUrlScheme {
        remote_plugin_id: String,
        scheme: String,
    },

    #[error(
        "backend returned an invalid local plugin id for remote plugin `{remote_plugin_id}`: {source}"
    )]
    InvalidPluginId {
        remote_plugin_id: String,
        #[source]
        source: PluginIdError,
    },

    #[error("failed to send remote plugin bundle download request to {url}: {category}")]
    DownloadRequest {
        url: String,
        category: &'static str,
    },

    #[error("remote plugin bundle download from {url} failed with status {status}: {body}")]
    DownloadStatus {
        url: String,
        status: StatusCode,
        body: String,
    },

    #[error("failed to read remote plugin bundle download response from {url}")]
    DownloadBody { url: String },

    #[error("remote plugin bundle download from {url} exceeded maximum size of {max_bytes} bytes")]
    DownloadTooLarge { url: String, max_bytes: u64 },

    #[error("remote plugin bundle download from {url} redirected to unsupported URL {final_url}")]
    UnsupportedBundleDownloadFinalUrl { url: String, final_url: String },

    #[error(
        "remote plugin bundle extracted size would be {bytes} bytes, exceeding the maximum total size of {max_bytes} bytes"
    )]
    ExtractedBundleTooLarge { bytes: u64, max_bytes: u64 },

    #[error("{context}: {source}")]
    Io {
        context: &'static str,
        #[source]
        source: io::Error,
    },

    #[error("{0}")]
    InvalidBundle(String),

    #[error("{0}")]
    Store(#[from] PluginStoreError),
}

impl RemotePluginBundleInstallError {
    fn io(context: &'static str, source: io::Error) -> Self {
        Self::Io { context, source }
    }

    /// Whether another download with a newly signed address may succeed.
    pub(crate) fn is_retryable(&self) -> bool {
        matches!(
            self,
            Self::DownloadRequest { .. }
                | Self::DownloadStatus { .. }
                | Self::DownloadBody { .. }
                | Self::Io { .. }
                | Self::Store(PluginStoreError::Io { .. })
        )
    }

    pub fn sub_error_type(&self) -> Option<String> {
        match self {
            Self::Io { context, .. } => Some(error_context_sub_error_type(context)),
            Self::Store(err) => err.sub_error_type(),
            Self::HttpClient(_)
            | Self::MissingReleaseVersion { .. }
            | Self::InvalidReleaseVersion { .. }
            | Self::MissingBundleDownloadUrl { .. }
            | Self::InvalidBundleDownloadUrl { .. }
            | Self::UnsupportedBundleDownloadUrlScheme { .. }
            | Self::InvalidPluginId { .. }
            | Self::DownloadRequest { .. }
            | Self::DownloadStatus { .. }
            | Self::DownloadBody { .. }
            | Self::DownloadTooLarge { .. }
            | Self::UnsupportedBundleDownloadFinalUrl { .. }
            | Self::ExtractedBundleTooLarge { .. }
            | Self::InvalidBundle(_) => None,
        }
    }
}

pub fn validate_remote_plugin_bundle(
    remote_plugin_id: &str,
    remote_marketplace_name: &str,
    plugin_name: &str,
    release_version: Option<&str>,
    bundle_download_url: Option<&str>,
    app_manifest: Option<JsonValue>,
) -> Result<ValidatedRemotePluginBundle, RemotePluginBundleInstallError> {
    let plugin_id = PluginId::new(plugin_name.to_string(), remote_marketplace_name.to_string())
        .map_err(|source| RemotePluginBundleInstallError::InvalidPluginId {
            remote_plugin_id: remote_plugin_id.to_string(),
            source,
        })?;
    let plugin_version = release_version
        .map(str::trim)
        .filter(|version| !version.is_empty())
        .ok_or_else(|| RemotePluginBundleInstallError::MissingReleaseVersion {
            remote_plugin_id: remote_plugin_id.to_string(),
        })?
        .to_string();
    validate_plugin_version_segment(&plugin_version).map_err(|message| {
        RemotePluginBundleInstallError::InvalidReleaseVersion {
            remote_plugin_id: remote_plugin_id.to_string(),
            message,
        }
    })?;
    let bundle_download_url = bundle_download_url
        .map(str::trim)
        .filter(|url| !url.is_empty())
        .ok_or_else(
            || RemotePluginBundleInstallError::MissingBundleDownloadUrl {
                remote_plugin_id: remote_plugin_id.to_string(),
            },
        )?
        .to_string();
    let parsed_bundle_url = Url::parse(&bundle_download_url).map_err(|source| {
        RemotePluginBundleInstallError::InvalidBundleDownloadUrl {
            remote_plugin_id: remote_plugin_id.to_string(),
            url: download::INVALID_URL.to_string(),
            source,
        }
    })?;
    if !is_allowed_bundle_download_url(&parsed_bundle_url) {
        return Err(
            RemotePluginBundleInstallError::UnsupportedBundleDownloadUrlScheme {
                remote_plugin_id: remote_plugin_id.to_string(),
                scheme: parsed_bundle_url.scheme().to_string(),
            },
        );
    }

    Ok(ValidatedRemotePluginBundle {
        plugin_id,
        plugin_version,
        remote_plugin_id: remote_plugin_id.to_string(),
        app_manifest,
        bundle_download_url,
    })
}

pub async fn download_and_install_remote_plugin_bundle(
    codex_home: PathBuf,
    bundle: ValidatedRemotePluginBundle,
    http_clients: &RouteAwareClientPool,
) -> Result<PluginInstallResult, RemotePluginBundleInstallError> {
    let mutation = acquire_install_mutation(&codex_home, &bundle).await?;
    download_and_install_remote_plugin_bundle_with_guard(codex_home, bundle, http_clients, mutation)
        .await
}

pub fn remote_cache_mutation_failed(error: &impl std::fmt::Display) -> String {
    format!("failed to acquire remote plugin cache mutation: {error}")
}

async fn acquire_install_mutation(
    codex_home: &Path,
    bundle: &ValidatedRemotePluginBundle,
) -> Result<crate::remote::RemotePluginCacheMutationGuard, RemotePluginBundleInstallError> {
    crate::remote::mark_remote_plugin_cache_mutation_in_flight(
        codex_home,
        bundle.plugin_id.marketplace_name(),
        bundle.plugin_id.plugin_name(),
    )
    .await
    .map_err(|error| {
        RemotePluginBundleInstallError::InvalidBundle(remote_cache_mutation_failed(&error))
    })
}

pub(crate) async fn download_and_install_remote_plugin_bundle_with_guard(
    codex_home: PathBuf,
    bundle: ValidatedRemotePluginBundle,
    http_clients: &RouteAwareClientPool,
    mutation: crate::remote::RemotePluginCacheMutationGuard,
) -> Result<PluginInstallResult, RemotePluginBundleInstallError> {
    let bundle_bytes =
        download_remote_plugin_bundle(&bundle.bundle_download_url, http_clients).await?;
    install_downloaded_remote_plugin_bundle(codex_home, bundle, bundle_bytes, mutation).await
}

async fn install_downloaded_remote_plugin_bundle(
    codex_home: PathBuf,
    bundle: ValidatedRemotePluginBundle,
    bundle_bytes: Vec<u8>,
    mutation: crate::remote::RemotePluginCacheMutationGuard,
) -> Result<PluginInstallResult, RemotePluginBundleInstallError> {
    tokio::task::spawn_blocking(move || {
        let _mutation = mutation;
        install_remote_plugin_bundle(codex_home, bundle, bundle_bytes, &_mutation)
    })
    .await
    .map_err(|err| {
        RemotePluginBundleInstallError::InvalidBundle(format!(
            "failed to join remote plugin bundle install task: {err}"
        ))
    })?
}

fn install_remote_plugin_bundle(
    codex_home: PathBuf,
    bundle: ValidatedRemotePluginBundle,
    bundle_bytes: Vec<u8>,
    mutation: &crate::remote::RemotePluginCacheMutationGuard,
) -> Result<PluginInstallResult, RemotePluginBundleInstallError> {
    let staging_root = codex_home.join(REMOTE_PLUGIN_INSTALL_STAGING_DIR);
    fs::create_dir_all(&staging_root).map_err(|source| {
        RemotePluginBundleInstallError::io(
            "failed to create remote plugin bundle staging directory",
            source,
        )
    })?;
    let extract_dir = tempfile::Builder::new()
        .prefix("remote-plugin-bundle-")
        .tempdir_in(&staging_root)
        .map_err(|source| {
            RemotePluginBundleInstallError::io(
                EXTRACTION_DIRECTORY_NOT_CREATED,
                source,
            )
        })?;

    // Keep the extracted root beneath the private temporary directory. Its own
    // permissions come from ordinary directory creation, not the TempDir wrapper.
    let extraction_root = extract_dir.path().join("plugin");
    extract_plugin_bundle_tar_gz(&bundle_bytes, &extraction_root)?;
    let plugin_root = find_extracted_plugin_root(&extraction_root)?;
    prepare_extracted_remote_plugin_root(&plugin_root, &bundle)?;
    let plugin_root = AbsolutePathBuf::try_from(plugin_root).map_err(|err| {
        RemotePluginBundleInstallError::InvalidBundle(format!(
            "failed to resolve extracted remote plugin bundle root: {err}"
        ))
    })?;

    let store = PluginStore::try_new(codex_home)?;
    let remote_plugin_id = bundle.remote_plugin_id;
    let pending_install = store
        .begin_install_from_extracted_bundle(
            plugin_root,
            extract_dir,
            bundle.plugin_id,
            bundle.plugin_version,
            || mutation.lock_for_publication(),
        )
        .map_err(RemotePluginBundleInstallError::from)?;
    store.write_remote_plugin_id(
        &pending_install.result().plugin_id,
        &remote_plugin_id,
    )?;
    pending_install.commit().map_err(RemotePluginBundleInstallError::from)
}

fn extract_plugin_bundle_tar_gz(
    bytes: &[u8],
    destination: &Path,
) -> Result<(), RemotePluginBundleInstallError> {
    unpack_plugin_bundle_tar_gz(
        bytes,
        destination,
        REMOTE_PLUGIN_BUNDLE_MAX_EXTRACTED_BYTES,
    )
    .map_err(|err| match err {
        PluginBundleUnpackError::ExtractedBundleTooLarge { bytes, max_bytes } => {
            RemotePluginBundleInstallError::ExtractedBundleTooLarge { bytes, max_bytes }
        }
        PluginBundleUnpackError::Io { context, source } => {
            RemotePluginBundleInstallError::io(context, source)
        }
        PluginBundleUnpackError::InvalidBundle(message) => {
            RemotePluginBundleInstallError::InvalidBundle(message)
        }
    })
}

fn find_extracted_plugin_root(
    extraction_root: &Path,
) -> Result<PathBuf, RemotePluginBundleInstallError> {
    if is_standard_plugin_root(extraction_root) {
        return Ok(extraction_root.to_path_buf());
    }

    Err(RemotePluginBundleInstallError::InvalidBundle(
        "remote plugin bundle did not contain a standard plugin root with plugin.json".to_string(),
    ))
}

fn is_standard_plugin_root(path: &Path) -> bool {
    find_plugin_manifest_path(path).is_some()
}
