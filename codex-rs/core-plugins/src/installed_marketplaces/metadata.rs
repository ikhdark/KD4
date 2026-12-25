//! Canonical Git marketplace configuration and persisted installation identity.
use crate::marketplace_add::MarketplaceSource;
use crate::marketplace_add::canonicalize_configured_git_source;
use crate::marketplace_add::canonicalize_git_sparse_paths;
use codex_config::types::MarketplaceConfig;
use codex_config::types::MarketplaceSourceType;
use serde::Deserialize;
use serde::Serialize;
use std::io::ErrorKind;
use std::io::Read;
use std::path::Path;
use std::path::PathBuf;
use std::time::SystemTime;
use super::metadata;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ConfiguredGitMarketplace {
    pub(crate) name: String,
    pub(crate) source: MarketplaceSource,
    pub(crate) sparse_paths: Vec<String>,
    last_revision: Option<String>,
}

impl ConfiguredGitMarketplace {
    pub(crate) fn git_source(&self) -> (&str, Option<&str>) {
        match &self.source {
            MarketplaceSource::Git { url, ref_name } => (url, ref_name.as_deref()),
            MarketplaceSource::Local { .. } => {
                unreachable!("configured Git marketplace must contain a canonical Git source")
            }
        }
    }
}

/// The `last_updated` value stored for a marketplace: UTC, in whole seconds.
pub(crate) fn last_updated_timestamp(at: SystemTime) -> String {
    chrono::DateTime::<chrono::Utc>::from(at).to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

pub(crate) fn parse_configured_git_marketplace(
    name: &str,
    marketplace: &toml::Value,
) -> Result<Option<ConfiguredGitMarketplace>, String> {
    if marketplace.get("source_type").and_then(toml::Value::as_str) != Some("git") {
        return Ok(None);
    }
    let marketplace = marketplace
        .clone()
        .try_into::<MarketplaceConfig>()
        .map_err(|err| format!("invalid configured Git marketplace: {err}"))?;
    let MarketplaceConfig {
        last_updated: _,
        last_revision,
        source_type,
        source,
        ref_name,
        sparse_paths,
    } = marketplace;
    if source_type != Some(MarketplaceSourceType::Git) {
        return Ok(None);
    }
    let raw_source =
        source.ok_or_else(|| "configured Git marketplace is missing source".to_string())?;
    let source = canonicalize_configured_git_source(&raw_source, ref_name)
        .map_err(|err| format!("invalid configured Git marketplace source: {err}"))?;
    let mut sparse_paths = sparse_paths.unwrap_or_default();
    canonicalize_git_sparse_paths(&mut sparse_paths);
    Ok(Some(ConfiguredGitMarketplace {
        name: name.to_string(),
        source,
        sparse_paths,
        last_revision,
    }))
}

pub(crate) fn configured_git_marketplace_source_identity(
    name: &str,
    marketplace: &toml::Value,
) -> Result<String, String> {
    let marketplace = parse_configured_git_marketplace(name, marketplace)?
        .ok_or_else(|| "marketplace is not configured as a Git source".to_string())?;
    let (source, ref_name) = marketplace.git_source();
    git_marketplace_source_identity(source, ref_name, &marketplace.sparse_paths)
}

const MARKETPLACE_INSTALL_METADATA_FILE: &str = ".codex-marketplace-install.json";
// Both readers and writers enforce this limit on the serialized metadata bytes.
const MAX_MARKETPLACE_INSTALL_METADATA_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) struct InstalledMarketplaceMetadata {
    source_type: MarketplaceSourceType,
    source: String,
    ref_name: Option<String>,
    sparse_paths: Vec<String>,
    pub(crate) revision: String,
}

pub(crate) fn installed_marketplace_source_identity(root: &Path) -> Result<Option<String>, String> {
    let Some(metadata) = read_installed_marketplace_metadata(root)? else {
        return Ok(None);
    };
    if metadata.source_type != MarketplaceSourceType::Git {
        return Err("installed marketplace identity is not a Git source".to_string());
    }
    git_marketplace_source_identity(
        &metadata.source,
        metadata.ref_name.as_deref(),
        &metadata.sparse_paths,
    )
    .map(Some)
}

pub(crate) fn read_installed_marketplace_metadata(
    root: &Path,
) -> Result<Option<InstalledMarketplaceMetadata>, String> {
    let file = match std::fs::File::open(installed_marketplace_metadata_path(root)) {
        Ok(file) => file,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(source_identity_unreadable(err)),
    };
    let mut contents = Vec::new();
    file.take(MAX_MARKETPLACE_INSTALL_METADATA_BYTES as u64 + 1)
        .read_to_end(&mut contents)
        .map_err(source_identity_unreadable)?;
    check_metadata_size(&contents)?;
    let mut metadata: InstalledMarketplaceMetadata = serde_json::from_slice(&contents)
        .map_err(source_identity_invalid)?;

    if metadata.source_type == MarketplaceSourceType::Git {
        let MarketplaceSource::Git { url, ref_name } =
            canonicalize_configured_git_source(&metadata.source, metadata.ref_name.take())
                .map_err(source_identity_invalid)?
        else {
            unreachable!("canonicalize_configured_git_source only returns Git sources");
        };
        metadata.source = url;
        metadata.ref_name = ref_name;
        canonicalize_git_sparse_paths(&mut metadata.sparse_paths);
    }
    Ok(Some(metadata))
}

pub(crate) fn git_marketplace_source_identity(
    source: &str,
    ref_name: Option<&str>,
    sparse_paths: &[String],
) -> Result<String, String> {
    serde_json::to_string(&("git", source, ref_name, sparse_paths)).map_err(|err| err.to_string())
}

/// Older plugin publications store the marketplace identity before source and
/// sparse-path normalization. Compare it without rewriting the publication.
pub(crate) fn recorded_git_marketplace_source_matches(recorded: &str, expected: &str) -> bool {
    if !recorded.starts_with("[\"git\",") || !expected.starts_with("[\"git\",") {
        return false;
    }
    let Ok(("git", source, ref_name, mut sparse_paths)) =
        serde_json::from_str::<(&str, String, Option<String>, Vec<String>)>(recorded)
    else {
        return false;
    };
    let Ok(MarketplaceSource::Git { url, ref_name }) =
        canonicalize_configured_git_source(&source, ref_name)
    else {
        return false;
    };
    canonicalize_git_sparse_paths(&mut sparse_paths);
    git_marketplace_source_identity(&url, ref_name.as_deref(), &sparse_paths)
        .is_ok_and(|identity| identity == expected)
}

impl InstalledMarketplaceMetadata {
    pub(crate) fn matches(&self, marketplace: &ConfiguredGitMarketplace, revision: &str) -> bool {
        let (source, ref_name) = marketplace.git_source();
        self.source_type == MarketplaceSourceType::Git
            && self.source == source
            && self.ref_name.as_deref() == ref_name
            && self.sparse_paths == marketplace.sparse_paths
            && self.revision == revision
    }
}

pub(crate) fn check_git_marketplace_metadata_size(
    source: &str,
    ref_name: Option<&str>,
    sparse_paths: &[String],
) -> Result<(), String> {
    // A full SHA-1 hash is the smallest revision Git can return. Reject input
    // that could never fit before running Git; the write checks the actual revision.
    const MINIMUM_GIT_REVISION: &str = "0000000000000000000000000000000000000000";
    serialize_git_marketplace_metadata(source, ref_name, sparse_paths, MINIMUM_GIT_REVISION)
        .map(|_| ())
}

/// Records source binding and the revision for both adds and upgrades.
pub(crate) fn write_installed_marketplace_metadata(
    root: &Path,
    source: &str,
    ref_name: Option<&str>,
    sparse_paths: &[String],
    revision: &str,
) -> Result<(), String> {
    let contents = serialize_git_marketplace_metadata(source, ref_name, sparse_paths, revision)?;
    use std::io::Write;
    let path = installed_marketplace_metadata_path(root);
    // The checkout is not trusted. Create the metadata entry without ever
    // opening a preexisting link, hard link, or other foreign object for write.
    let mut file = std::fs::OpenOptions::new().write(true).create_new(true).open(&path)
        .map_err(|err| format!("failed to create activated marketplace metadata: {err}"))?;
    file.write_all(&contents)
        .map_err(|err| format!("failed to write activated marketplace metadata: {err}"))
}

fn serialize_git_marketplace_metadata(
    source: &str,
    ref_name: Option<&str>,
    sparse_paths: &[String],
    revision: &str,
) -> Result<Vec<u8>, String> {
    let metadata = InstalledMarketplaceMetadata {
        source_type: MarketplaceSourceType::Git,
        source: source.to_string(),
        ref_name: ref_name.map(str::to_string),
        sparse_paths: sparse_paths.to_vec(),
        revision: revision.to_string(),
    };
    let contents = serde_json::to_vec_pretty(&metadata)
        .map_err(|err| format!("failed to serialize activated marketplace metadata: {err}"))?;
    check_metadata_size(&contents)?;
    Ok(contents)
}

fn check_metadata_size(contents: &[u8]) -> Result<(), String> {
    if contents.len() > MAX_MARKETPLACE_INSTALL_METADATA_BYTES {
        return Err(format!(
            "marketplace source identity is too large (maximum {MAX_MARKETPLACE_INSTALL_METADATA_BYTES} bytes)"
        ));
    }
    Ok(())
}

fn installed_marketplace_metadata_path(root: &Path) -> PathBuf {
    root.join(MARKETPLACE_INSTALL_METADATA_FILE)
}

/// Source binding is independent of revision: a compatible source may advance.
pub(crate) fn configured_marketplace_source_identity(
    marketplace_name: &str,
    marketplace: &toml::Value,
) -> Result<String, String> {
    match marketplace.get("source_type").and_then(toml::Value::as_str) {
        Some("git") => metadata::configured_git_marketplace_source_identity(marketplace_name, marketplace),
        Some("local") => {
            let source = marketplace.get("source").and_then(toml::Value::as_str)
                .filter(|source| !source.is_empty()).ok_or_else(|| "local marketplace is missing source".to_string())?;
            local_marketplace_source_identity(Path::new(source))
        }
        _ => Err(format!("marketplace `{marketplace_name}` has no verifiable source; add or upgrade it again")),
    }
}

fn local_marketplace_source_identity(root: &Path) -> Result<String, String> {
    let root = std::fs::canonicalize(root)
        .map_err(|err| format!("failed to resolve marketplace source: {err}"))?;
    serde_json::to_string(&("local", root)).map_err(|err| err.to_string())
}

pub(crate) fn marketplace_source_identity(root: &Path) -> Result<String, String> {
    metadata::installed_marketplace_source_identity(root)?
        .map_or_else(|| local_marketplace_source_identity(root), Ok)
}

fn source_identity_unreadable(err: std::io::Error) -> String {
    format!("failed to read marketplace source identity: {err}")
}

fn source_identity_invalid(err: impl std::fmt::Display) -> String {
    format!("invalid marketplace source identity: {err}")
}
