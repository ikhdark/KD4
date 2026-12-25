use super::MarketplaceAddError;
use super::source::MarketplaceSource;
use super::source::canonicalize_configured_git_source;
use super::source::canonicalize_git_sparse_paths;
use crate::installed_marketplaces::metadata::last_updated_timestamp;
use crate::installed_marketplaces::resolve_configured_marketplace_root;
use crate::marketplace::validate_marketplace_root;
use codex_config::CONFIG_TOML_FILE;
use codex_config::MarketplaceConfigUpdate;
use codex_config::record_user_marketplace;
use codex_utils_absolute_path::paths_match_after_normalization;
use std::fs;
use std::io::ErrorKind;
use std::path::Path;
use std::path::PathBuf;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct MarketplaceInstallMetadata {
    source: InstalledMarketplaceSource,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum InstalledMarketplaceSource {
    Git {
        url: String,
        ref_name: Option<String>,
        sparse_paths: Vec<String>,
    },
    Local {
        path: String,
    },
}

pub(super) fn record_added_marketplace_entry(
    codex_home: &Path,
    marketplace_name: &str,
    install_metadata: &MarketplaceInstallMetadata,
    last_revision: Option<&str>,
) -> Result<(), MarketplaceAddError> {
    let source = install_metadata.config_source();
    let timestamp = utc_timestamp_now()?;
    let update = MarketplaceConfigUpdate {
        last_updated: &timestamp,
        last_revision,
        source_type: install_metadata.config_source_type(),
        source: &source,
        ref_name: install_metadata.ref_name(),
        sparse_paths: install_metadata.sparse_paths(),
    };

    record_user_marketplace(codex_home, marketplace_name, &update).map_err(|err| {
        MarketplaceAddError::Internal(format!(
            "failed to add marketplace '{marketplace_name}' to user config.toml: {err}"
        ))
    })
}

pub(super) struct ReusableMarketplace {
    pub(super) root: PathBuf,
    pub(super) name: String,
    pub(super) last_revision: Option<String>,
}

/// Returns the validated root and name with the recorded revision so re-adding
/// the source does not discard it.
pub(super) fn installed_marketplace_root_for_source(
    codex_home: &Path,
    install_root: &Path,
    install_metadata: &MarketplaceInstallMetadata,
) -> Result<Option<ReusableMarketplace>, MarketplaceAddError> {
    let config_path = codex_home.join(CONFIG_TOML_FILE);
    let config = match fs::read_to_string(&config_path) {
        Ok(config) => config,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(MarketplaceAddError::Internal(format!(
                "failed to read user config {}: {err}",
                config_path.display()
            )));
        }
    };
    let config: toml::Value = toml::from_str(&config).map_err(|err| {
        MarketplaceAddError::Internal(format!(
            "failed to parse user config {}: {err}",
            config_path.display()
        ))
    })?;
    let Some(marketplaces) = config.get("marketplaces").and_then(toml::Value::as_table) else {
        return Ok(None);
    };

    for (marketplace_name, marketplace) in marketplaces {
        if !install_metadata.matches_config(marketplace) {
            continue;
        }
        let root = match &install_metadata.source {
            // The match above may go through a configured alias (for example a Windows
            // junction). Validate and return the resolved request root so retargeting
            // that alias cannot change the root the caller re-records.
            InstalledMarketplaceSource::Local { path } => PathBuf::from(path),
            InstalledMarketplaceSource::Git { .. } => {
                let Some(root) = resolve_configured_marketplace_root(
                    marketplace_name,
                    marketplace,
                    install_root,
                ) else {
                    continue;
                };
                root
            }
        };
        if let Ok(name) = validate_marketplace_root(&root) {
            let last_revision = marketplace
                .get("last_revision")
                .and_then(toml::Value::as_str)
                .map(str::to_string);
            return Ok(Some(ReusableMarketplace {
                root,
                name,
                last_revision,
            }));
        }
    }

    Ok(None)
}

pub(super) fn find_marketplace_root_by_name(
    codex_home: &Path,
    install_root: &Path,
    marketplace_name: &str,
) -> Result<Option<PathBuf>, MarketplaceAddError> {
    let config_path = codex_home.join(CONFIG_TOML_FILE);
    let config = match fs::read_to_string(&config_path) {
        Ok(config) => config,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(MarketplaceAddError::Internal(format!(
                "failed to read user config {}: {err}",
                config_path.display()
            )));
        }
    };
    let config: toml::Value = toml::from_str(&config).map_err(|err| {
        MarketplaceAddError::Internal(format!(
            "failed to parse user config {}: {err}",
            config_path.display()
        ))
    })?;
    let Some(marketplace) = config
        .get("marketplaces")
        .and_then(toml::Value::as_table)
        .and_then(|marketplaces| marketplaces.get(marketplace_name))
    else {
        return Ok(None);
    };

    let Some(root) =
        resolve_configured_marketplace_root(marketplace_name, marketplace, install_root)
    else {
        return Ok(None);
    };
    if validate_marketplace_root(&root).is_ok() {
        Ok(Some(root))
    } else {
        Ok(None)
    }
}

impl MarketplaceInstallMetadata {
    pub(super) fn from_source(source: &MarketplaceSource, sparse_paths: &[String]) -> Result<Self, MarketplaceAddError> {
        let source = match source {
            MarketplaceSource::Git { url, ref_name } => InstalledMarketplaceSource::Git {
                url: url.clone(),
                ref_name: ref_name.clone(),
                sparse_paths: sparse_paths.to_vec(),
            },
            MarketplaceSource::Local { path } => InstalledMarketplaceSource::Local {
                path: path.to_str().ok_or_else(|| MarketplaceAddError::InvalidRequest(
                    "resolved marketplace path cannot be represented in configuration".to_string()
                ))?.to_owned(),
            },
        };
        Ok(Self { source })
    }

    fn config_source_type(&self) -> &'static str {
        match &self.source {
            InstalledMarketplaceSource::Git { .. } => "git",
            InstalledMarketplaceSource::Local { .. } => "local",
        }
    }

    fn config_source(&self) -> String {
        match &self.source {
            InstalledMarketplaceSource::Git { url, .. } => url.clone(),
            InstalledMarketplaceSource::Local { path } => path.clone(),
        }
    }

    fn ref_name(&self) -> Option<&str> {
        match &self.source {
            InstalledMarketplaceSource::Git { ref_name, .. } => ref_name.as_deref(),
            InstalledMarketplaceSource::Local { .. } => None,
        }
    }

    fn sparse_paths(&self) -> &[String] {
        match &self.source {
            InstalledMarketplaceSource::Git { sparse_paths, .. } => sparse_paths,
            InstalledMarketplaceSource::Local { .. } => &[],
        }
    }

    fn matches_config(&self, marketplace: &toml::Value) -> bool {
        if marketplace.get("source_type").and_then(toml::Value::as_str)
            != Some(self.config_source_type())
        {
            return false;
        }
        let Some(source) = marketplace.get("source").and_then(toml::Value::as_str) else {
            return false;
        };
        let ref_name = match marketplace.get("ref") {
            None => None,
            Some(value) => {
                let Some(value) = value.as_str() else {
                    return false;
                };
                Some(value)
            }
        };
        let Some(mut sparse_paths) = config_sparse_paths(marketplace) else {
            return false;
        };

        match &self.source {
            InstalledMarketplaceSource::Local { path } => {
                ref_name.is_none()
                    && sparse_paths.is_empty()
                    && paths_match_after_normalization(source, path)
            }
            InstalledMarketplaceSource::Git {
                url,
                ref_name: expected_ref,
                sparse_paths: expected_paths,
            } => {
                canonicalize_git_sparse_paths(&mut sparse_paths);
                &sparse_paths == expected_paths
                    && matches!(
                        canonicalize_configured_git_source(source, ref_name.map(str::to_string)),
                        Ok(MarketplaceSource::Git { url: configured_url, ref_name: configured_ref })
                            if &configured_url == url && &configured_ref == expected_ref
                    )
            }
        }
    }
}

fn config_sparse_paths(marketplace: &toml::Value) -> Option<Vec<String>> {
    match marketplace.get("sparse_paths") {
        None => Some(Vec::new()),
        Some(paths) => paths
            .as_array()?
            .iter()
            .map(|path| path.as_str().map(str::to_string))
            .collect(),
    }
}

fn utc_timestamp_now() -> Result<String, MarketplaceAddError> {
    let now = SystemTime::now();
    now.duration_since(UNIX_EPOCH).map_err(|err| {
        MarketplaceAddError::Internal(format!("system clock is before Unix epoch: {err}"))
    })?;
    Ok(last_updated_timestamp(now))
}
