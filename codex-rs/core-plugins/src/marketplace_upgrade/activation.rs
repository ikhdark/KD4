use super::ConfiguredGitMarketplace;
use crate::installed_marketplaces::lock_marketplace_publication;
use crate::marketplace_add::MarketplaceSource;
use crate::marketplace_add::canonicalize_configured_git_source;
use crate::marketplace_add::canonicalize_git_sparse_paths;
use codex_config::types::MarketplaceSourceType;
use serde::Deserialize;
use serde::Serialize;
use std::io::ErrorKind;
use std::io::Read;
use std::path::Path;
use std::path::PathBuf;
use tempfile::TempDir;
use tracing::warn;

const MARKETPLACE_INSTALL_METADATA_FILE: &str = ".codex-marketplace-install.json";
// Both readers and writers enforce this limit on the serialized metadata bytes.
const MAX_MARKETPLACE_INSTALL_METADATA_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(super) struct InstalledMarketplaceMetadata {
    source_type: MarketplaceSourceType,
    source: String,
    ref_name: Option<String>,
    sparse_paths: Vec<String>,
    pub(super) revision: String,
}

pub(crate) fn installed_marketplace_source_identity(root: &Path) -> Result<Option<String>, String> {
    let Some(metadata) = read_installed_marketplace_metadata(root)? else {
        return Ok(None);
    };
    if metadata.source_type != MarketplaceSourceType::Git {
        return Err("installed marketplace identity is not a Git source".to_string());
    }
    git_source_identity(
        &metadata.source,
        metadata.ref_name.as_deref(),
        &metadata.sparse_paths,
    )
    .map(Some)
}

pub(super) fn read_installed_marketplace_metadata(
    root: &Path,
) -> Result<Option<InstalledMarketplaceMetadata>, String> {
    let file = match std::fs::File::open(installed_marketplace_metadata_path(root)) {
        Ok(file) => file,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(format!("failed to read marketplace source identity: {err}")),
    };
    let mut contents = Vec::new();
    file.take(MAX_MARKETPLACE_INSTALL_METADATA_BYTES as u64 + 1)
        .read_to_end(&mut contents)
        .map_err(|err| format!("failed to read marketplace source identity: {err}"))?;
    check_metadata_size(&contents)?;
    let mut metadata: InstalledMarketplaceMetadata = serde_json::from_slice(&contents)
        .map_err(|err| format!("invalid marketplace source identity: {err}"))?;

    if metadata.source_type == MarketplaceSourceType::Git {
        let MarketplaceSource::Git { url, ref_name } =
            canonicalize_configured_git_source(&metadata.source, metadata.ref_name.take())
                .map_err(|err| format!("invalid marketplace source identity: {err}"))?
        else {
            unreachable!("canonicalize_configured_git_source only returns Git sources");
        };
        metadata.source = url;
        metadata.ref_name = ref_name;
        canonicalize_git_sparse_paths(&mut metadata.sparse_paths);
    }
    Ok(Some(metadata))
}

pub(super) fn git_source_identity(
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
    git_source_identity(&url, ref_name.as_deref(), &sparse_paths)
        .is_ok_and(|identity| identity == expected)
}

pub(super) fn installed_marketplace_metadata_matches(
    root: &Path,
    marketplace: &ConfiguredGitMarketplace,
    revision: &str,
) -> bool {
    let metadata = match read_installed_marketplace_metadata(root) {
        Ok(Some(metadata)) => metadata,
        Ok(None) => return false,
        Err(err) => {
            warn!(
                marketplace = marketplace.name,
                error = %err,
                "failed to read activated marketplace metadata"
            );
            return false;
        }
    };
    let (source, ref_name) = marketplace.git_source();
    metadata.source_type == MarketplaceSourceType::Git
        && metadata.source == source
        && metadata.ref_name.as_deref() == ref_name
        && metadata.sparse_paths == marketplace.sparse_paths
        && metadata.revision == revision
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

pub(super) fn activate_marketplace_root(
    destination: &Path,
    marketplace_name: &str,
    staged_dir: TempDir,
    after_activate: impl FnOnce() -> Result<(), String>,
) -> Result<(), String> {
    let staged_root = staged_dir.path();
    let Some(parent) = destination.parent() else {
        return Err(format!(
            "failed to determine marketplace install parent for {}",
            destination.display()
        ));
    };
    std::fs::create_dir_all(parent).map_err(|err| {
        format!(
            "failed to create marketplace install parent {}: {err}",
            parent.display()
        )
    })?;

    // The staged directory argument and private backup storage outlive the
    // publication guard, so cleanup of either checkout happens off the fence.
    // The caller already owns the operation lease; no Git work may occur here.
    let backup_dir;
    let _publication = lock_marketplace_publication(parent, marketplace_name)
        .map_err(|err| format!("failed to lock marketplace publication: {err}"))?;
    if destination.exists() {
        backup_dir = tempfile::Builder::new()
            .prefix("marketplace-backup-")
            .tempdir_in(parent)
            .map_err(|err| {
                format!(
                    "failed to create marketplace backup directory in {}: {err}",
                    parent.display()
                )
            })?;
        let backup_root = backup_dir.path().join("root");
        std::fs::rename(destination, &backup_root).map_err(|err| {
            format!(
                "failed to move previous marketplace root out of the way at {}: {err}",
                destination.display()
            )
        })?;

        if let Err(err) = std::fs::rename(staged_root, destination) {
            let rollback_result = std::fs::rename(&backup_root, destination);
            return match rollback_result {
                Ok(()) => Err(format!(
                    "failed to activate upgraded marketplace at {}: {err}",
                    destination.display()
                )),
                Err(rollback_err) => {
                    let backup_path = backup_dir.keep().join("root");
                    Err(format!(
                        "failed to activate upgraded marketplace at {}: {err}; failed to restore previous marketplace root (left at {}): {rollback_err}",
                        destination.display(),
                        backup_path.display()
                    ))
                }
            };
        }

        if let Err(err) = after_activate() {
            let rollback_result = std::fs::rename(destination, staged_root)
                .and_then(|()| std::fs::rename(&backup_root, destination));
            return match rollback_result {
                Ok(()) => Err(err),
                Err(rollback_err) => {
                    let backup_path = backup_dir.keep().join("root");
                    Err(format!(
                        "{err}; failed to restore previous marketplace root at {} (left at {}): {rollback_err}",
                        destination.display(),
                        backup_path.display()
                    ))
                }
            };
        }

        return Ok(());
    }

    std::fs::rename(staged_root, destination).map_err(|err| {
        format!(
            "failed to activate upgraded marketplace at {}: {err}",
            destination.display()
        )
    })?;
    if let Err(err) = after_activate() {
        return match std::fs::rename(destination, staged_root) {
            Ok(()) => Err(err),
            Err(rollback_err) => Err(format!(
                "{err}; failed to move newly activated marketplace root out of {}: {rollback_err}",
                destination.display()
            )),
        };
    }

    Ok(())
}

fn installed_marketplace_metadata_path(root: &Path) -> PathBuf {
    root.join(MARKETPLACE_INSTALL_METADATA_FILE)
}
