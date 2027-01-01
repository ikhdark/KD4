use crate::installed_marketplaces::base_user_config;
use crate::installed_marketplaces::configured_plugins_of_marketplace;
use crate::installed_marketplaces::marketplace_install_root;
use crate::installed_marketplaces::marketplace_operation_unavailable;
use crate::loader::refresh_non_curated_plugin_cache_if_contents_changed_detailed;
use crate::marketplace_policy::validate_marketplace_name_for_add;
use crate::marketplace_policy::validate_marketplace_source_for_add;
use crate::installed_marketplaces::metadata::check_git_marketplace_metadata_size;
use crate::installed_marketplaces::metadata::git_marketplace_source_identity;
use crate::installed_marketplaces::metadata::installed_marketplace_source_identity;
use crate::installed_marketplaces::metadata::write_installed_marketplace_metadata;
use crate::marketplace_upgrade::activation::activate_marketplace_root;
use codex_config::ConfigRequirements;
use codex_plugin::PluginId;
use codex_utils_absolute_path::AbsolutePathBuf;
use std::fs;
use std::path::Path;
use std::path::PathBuf;
use tempfile::Builder;
use tracing::warn;

mod install;
mod metadata;
mod source;

use install::ensure_marketplace_destination_is_inside_install_root;
use install::marketplace_staging_root;
use install::safe_marketplace_dir_name;
use metadata::MarketplaceInstallMetadata;
use metadata::find_marketplace_root_by_name;
use metadata::installed_from_repository;
use metadata::installed_marketplace_root_for_source;
use metadata::record_added_marketplace_entry;
pub(crate) use source::MarketplaceSource;
pub(crate) use source::canonicalize_configured_git_source;
pub(crate) use source::canonicalize_git_sparse_paths;
pub(crate) use source::normalize_git_url;
pub(crate) use source::normalize_github_shorthand_url;
pub(crate) use source::parse_marketplace_source;
use source::validate_marketplace_source_root;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MarketplaceAddRequest {
    pub source: String,
    pub ref_name: Option<String>,
    pub sparse_paths: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MarketplaceAddOutcome {
    pub marketplace_name: String,
    pub source_display: String,
    pub installed_root: AbsolutePathBuf,
    pub already_added: bool,
    /// Another ref or other sparse paths of the same repository were installed before.
    pub replaced: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum MarketplaceAddError {
    #[error("{0}")]
    InvalidRequest(String),
    #[error("{0}")]
    Internal(String),
}

enum AddFailure {
    /// The marketplace changed between two reads of one attempt.
    Changed,
    Failed(MarketplaceAddError),
}

impl From<MarketplaceAddError> for AddFailure {
    fn from(error: MarketplaceAddError) -> Self {
        Self::Failed(error)
    }
}

const KEEPS_CHANGING: &str = "another program keeps changing this marketplace";

impl MarketplaceAddError {
    fn conflicting_source(marketplace_name: &str) -> Self {
        Self::InvalidRequest(format!(
            "marketplace '{marketplace_name}' is already added from a different source; remove it before adding this source"
        ))
    }
}

pub async fn add_marketplace(
    codex_home: PathBuf,
    requirements: ConfigRequirements,
    request: MarketplaceAddRequest,
) -> Result<MarketplaceAddOutcome, MarketplaceAddError> {
    tokio::task::spawn_blocking(move || {
        add_marketplace_sync(codex_home.as_path(), &requirements, request)
    })
    .await
    .map_err(|err| MarketplaceAddError::Internal(format!("failed to add marketplace: {err}")))?
}

fn already_added_outcome(
    marketplace_name: String,
    source: &MarketplaceSource,
    existing_root: PathBuf,
) -> Result<MarketplaceAddOutcome, MarketplaceAddError> {
    Ok(MarketplaceAddOutcome {
        marketplace_name,
        source_display: source.display(),
        installed_root: AbsolutePathBuf::try_from(existing_root).map_err(installed_root_unresolved)?,
        already_added: true,
        replaced: false,
    })
}

fn add_marketplace_sync(
    codex_home: &Path,
    requirements: &ConfigRequirements,
    request: MarketplaceAddRequest,
) -> Result<MarketplaceAddOutcome, MarketplaceAddError> {
    let attempt = |request| add_marketplace_once(codex_home, requirements, request);
    let result = match attempt(request.clone()) {
        Err(AddFailure::Changed) => attempt(request),
        result => result,
    };
    let outcome = result.map_err(|failure| match failure {
        AddFailure::Changed => MarketplaceAddError::Internal(KEEPS_CHANGING.to_string()),
        AddFailure::Failed(error) => error,
    })?;
    if outcome.replaced {
        refresh_installed_plugins(codex_home, &outcome);
    }
    Ok(outcome)
}

/// Installed plugins are bound to the ref they came from. Bind them to the new one.
fn refresh_installed_plugins(codex_home: &Path, outcome: &MarketplaceAddOutcome) {
    let refreshed = base_user_config(codex_home).and_then(|config| {
        let plugins = configured_plugins_of_marketplace(&config, &outcome.marketplace_name)
            .iter()
            .map(PluginId::as_key)
            .collect::<Vec<_>>();
        refresh_non_curated_plugin_cache_if_contents_changed_detailed(
            codex_home,
            std::slice::from_ref(&outcome.installed_root),
            &plugins,
        )
    });
    let errors = match refreshed {
        Ok(refreshed) => refreshed.errors.into_iter().map(|error| error.message).collect(),
        Err(error) => vec![error],
    };
    for error in errors {
        // The next load of such a plugin finds the old source and repairs it.
        warn!(marketplace = outcome.marketplace_name, %error, "could not refresh an installed plugin");
    }
}

fn add_marketplace_once(
    codex_home: &Path,
    requirements: &ConfigRequirements,
    request: MarketplaceAddRequest,
) -> Result<MarketplaceAddOutcome, AddFailure> {
    let MarketplaceAddRequest {
        source,
        ref_name,
        mut sparse_paths,
    } = request;
    let source = parse_marketplace_source(&source, ref_name)?;
    let managed_marketplace_name =
        validate_marketplace_source_for_add(codex_home, requirements, &source)
            .map_err(MarketplaceAddError::InvalidRequest)?;
    if !sparse_paths.is_empty() && !matches!(source, MarketplaceSource::Git { .. }) {
        return Err(MarketplaceAddError::InvalidRequest(
            "--sparse is only supported for git marketplace sources".to_string(),
        )
        .into());
    }

    canonicalize_git_sparse_paths(&mut sparse_paths);
    let install_root = marketplace_install_root(codex_home);
    fs::create_dir_all(&install_root).map_err(|err| {
        MarketplaceAddError::Internal(format!(
            "failed to create marketplace install directory {}: {err}",
            install_root.display()
        ))
    })?;

    let install_metadata = MarketplaceInstallMetadata::from_source(&source, &sparse_paths)?;
    if let Some(existing) =
        installed_marketplace_root_for_source(codex_home, &install_root, &install_metadata)?
    {
        let marketplace_name = existing.name;
        validate_marketplace_name_for_add(managed_marketplace_name, &marketplace_name)
            .map_err(MarketplaceAddError::InvalidRequest)?;
        let _operation = crate::installed_marketplaces::lock_marketplace_operation(codex_home, &marketplace_name)
            .map_err(|err| MarketplaceAddError::Internal(marketplace_operation_unavailable(err)))?;
        // The optimistic source lookup is not publication authority. Re-read
        // source, root and revision under the same lease used by remove/upgrade.
        let current =
            installed_marketplace_root_for_source(codex_home, &install_root, &install_metadata)?
                .filter(|current| current.name == marketplace_name)
                .ok_or(AddFailure::Changed)?;
        record_added_marketplace_entry(
            codex_home,
            &marketplace_name,
            &install_metadata,
            current.last_revision.as_deref(),
        )?;
        return Ok(already_added_outcome(marketplace_name, &source, current.root)?);
    }

    let (url, ref_name) = match &source {
        MarketplaceSource::Git { url, ref_name } => (url, ref_name.as_deref()),
        MarketplaceSource::Local { path } => {
            let marketplace_name = validate_marketplace_source_root(path)?;
            validate_marketplace_name_for_add(managed_marketplace_name, &marketplace_name)
                .map_err(MarketplaceAddError::InvalidRequest)?;
            let _operation = crate::installed_marketplaces::lock_marketplace_operation(codex_home, &marketplace_name)
                .map_err(|err| MarketplaceAddError::Internal(marketplace_operation_unavailable(err)))?;
            if validate_marketplace_source_root(path)? != marketplace_name {
                return Err(AddFailure::Changed);
            }
            if let Some(winner) =
                installed_marketplace_root_for_source(codex_home, &install_root, &install_metadata)?
                    .filter(|winner| winner.name == marketplace_name)
            {
                return Ok(already_added_outcome(marketplace_name, &source, winner.root)?);
            }
            if find_marketplace_root_by_name(codex_home, &install_root, &marketplace_name)?.is_some() {
                return Err(MarketplaceAddError::conflicting_source(&marketplace_name).into());
            }
            record_added_marketplace_entry(
                codex_home,
                &marketplace_name,
                &install_metadata,
                /*last_revision*/ None,
            )?;
            return Ok(MarketplaceAddOutcome {
                marketplace_name,
                source_display: source.display(),
                installed_root: AbsolutePathBuf::try_from(path.clone()).map_err(installed_root_unresolved)?,
                already_added: false,
                replaced: false,
            });
        }
    };
    check_git_marketplace_metadata_size(url, ref_name, &sparse_paths)
        .map_err(MarketplaceAddError::InvalidRequest)?;
    let staging_root = marketplace_staging_root(&install_root);
    fs::create_dir_all(&staging_root).map_err(|err| {
        MarketplaceAddError::Internal(format!(
            "failed to create marketplace staging directory {}: {err}",
            staging_root.display()
        ))
    })?;
    let staged_dir = Builder::new()
        .prefix("marketplace-add-")
        .tempdir_in(&staging_root)
        .map_err(|err| {
            MarketplaceAddError::Internal(format!(
                "failed to create temporary marketplace directory in {}: {err}",
                staging_root.display()
            ))
        })?;
    let staged_root = staged_dir.path().to_path_buf();

    let revision = install::clone_git_source(url, ref_name, &sparse_paths, &staged_root)?;

    let marketplace_name = validate_marketplace_source_root(&staged_root)?;
    validate_marketplace_name_for_add(managed_marketplace_name, &marketplace_name)
        .map_err(MarketplaceAddError::InvalidRequest)?;
    write_installed_marketplace_metadata(
        &staged_root,
        url,
        ref_name,
        &sparse_paths,
        &revision,
    )
    .map_err(MarketplaceAddError::Internal)?;

    let destination = install_root.join(safe_marketplace_dir_name(&marketplace_name)?);
    ensure_marketplace_destination_is_inside_install_root(&install_root, &destination)?;
    // Downloads remain private and independent. Serialize only this name's
    // final revalidation/publication/config transaction and its rollback.
    let _operation = crate::installed_marketplaces::lock_marketplace_operation(codex_home, &marketplace_name)
        .map_err(|err| MarketplaceAddError::Internal(marketplace_operation_unavailable(err)))?;
    // An identical source may have published while this checkout was being
    // prepared. Reuse the verified winner without changing its revision/config.
    let existing_root = find_marketplace_root_by_name(codex_home, &install_root, &marketplace_name)?;
    if let Some(winner) = &existing_root
        && winner == &destination
        && let Some(winner_identity) =
            installed_marketplace_source_identity(winner).map_err(MarketplaceAddError::Internal)?
        && winner_identity
            == git_marketplace_source_identity(url, ref_name, &sparse_paths)
                .map_err(MarketplaceAddError::Internal)?
        && validate_marketplace_source_root(winner).is_ok_and(|name| name == marketplace_name)
    {
        return Ok(already_added_outcome(marketplace_name, &source, destination)?);
    }
    // The repository decides whom the user trusts. Another one never takes over
    // the name; another ref or other paths of the same one replace the checkout.
    let replaced = destination.exists() || existing_root.is_some();
    if replaced
        && (existing_root.as_ref().is_some_and(|root| root != &destination)
            || !installed_from_repository(codex_home, &destination, &marketplace_name, url)?)
    {
        return Err(MarketplaceAddError::conflicting_source(&marketplace_name).into());
    }
    activate_marketplace_root(&destination, &marketplace_name, staged_dir, || {
        record_added_marketplace_entry(
            codex_home,
            &marketplace_name,
            &install_metadata,
            Some(&revision),
        )
        .map_err(|err| err.to_string())
    })
    .map_err(MarketplaceAddError::Internal)?;

    Ok(MarketplaceAddOutcome {
        marketplace_name,
        source_display: source.display(),
        installed_root: AbsolutePathBuf::try_from(destination).map_err(installed_root_unresolved)?,
        already_added: false,
        replaced,
    })
}

fn installed_root_unresolved(err: std::io::Error) -> MarketplaceAddError {
    MarketplaceAddError::Internal(format!("failed to resolve installed marketplace root: {err}"))
}
