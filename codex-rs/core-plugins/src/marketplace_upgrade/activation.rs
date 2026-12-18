use super::ConfiguredGitMarketplace;
use crate::installed_marketplaces::lock_marketplace_publication;
use crate::installed_marketplaces::metadata::read_installed_marketplace_metadata;
use std::path::Path;
use tempfile::TempDir;
use tracing::warn;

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
    metadata.matches(marketplace, revision)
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
