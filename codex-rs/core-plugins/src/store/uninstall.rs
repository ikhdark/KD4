//! Owns the transaction that removes a plugin from the store.

use std::fs;
use std::path::Path;
use std::path::PathBuf;

use codex_plugin::PluginId;
use tracing::warn;

use crate::store::PluginStore;
use crate::store::PluginStoreError;
use crate::store::RetiredPluginRoot;
use crate::store::recovery::TransactionPhase;
use crate::store::recovery::TransactionRecovery;
use crate::store::recovery::UNINSTALL_TRANSACTION_PREFIX;
use crate::store::recovery::config_plugin_state;
use crate::store::recovery::plugin_path_exists;
use crate::store::try_lock_plugin_cache_entry;

#[derive(Debug)]
pub(crate) struct PendingPluginUninstall {
    target_root: PathBuf,
    backup_root: Option<PathBuf>,
    transaction_dir: Option<tempfile::TempDir>,
    committed: bool,
    _entry_lock: fs::File,
    recovery: Option<TransactionRecovery>,
}

impl PendingPluginUninstall {
    pub(crate) fn prepare_config_clear(
        &mut self,
        codex_home: &Path,
        plugin_id: &PluginId,
    ) -> Result<(), PluginStoreError> {
        if let Some(recovery) = self.recovery.as_mut() {
            let key = plugin_id.as_key();
            let (present, _) = config_plugin_state(codex_home, &self.target_root, &key)
                .map_err(|err| PluginStoreError::io("failed to inspect plugin config before clearing", err))?;
            // A missing key cannot attest to this removal. Keep the backup
            // recoverable until the normal cache-only commit removes its record.
            if present {
                recovery.set_phase(TransactionPhase::Clearing(key))
                    .map_err(|err| PluginStoreError::io("failed to record plugin config clear intent", err))?;
            }
        }
        Ok(())
    }

    pub(crate) fn commit(self) -> Result<(), PluginStoreError> {
        // The retired tree is cleaned up after the per-entry lock is released.
        drop(self.commit_with_retired_root()?);
        Ok(())
    }

    pub(crate) fn commit_with_retired_root(mut self) -> Result<Option<RetiredPluginRoot>, PluginStoreError> {
        if let Some(recovery) = self.recovery.as_ref()
            && let Err(error) = fs::remove_file(&recovery.path)
        {
            if matches!(recovery.record.phase, TransactionPhase::Clearing(_)) {
                // The caller cleared config. Leave recovery ownership intact
                // rather than resurrect a durably cleared plugin.
                self.committed = true;
                let _ = self.transaction_dir.take().map(tempfile::TempDir::keep);
            }
            return Err(PluginStoreError::io("failed to commit plugin cache removal", error));
        }
        self.committed = true;
        Ok(self.backup_root.take().zip(self.transaction_dir.take())
            .map(|(base, transaction_dir)| RetiredPluginRoot { base, _transaction_dir: transaction_dir }))
    }
}

impl Drop for PendingPluginUninstall {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        let Some(backup_root) = self.backup_root.as_ref() else {
            return;
        };
        if let Err(err) = fs::rename(backup_root, &self.target_root) {
            let preserved_at = self.transaction_dir.take().map(tempfile::TempDir::keep);
            warn!(
                target: "codex_core_plugins::store",
                "failed to roll back plugin uninstall at {}: {err}; plugin files preserved at {}",
                self.target_root.display(),
                preserved_at.as_deref().map_or_else(
                    || "<unknown>".to_string(),
                    |path| path.display().to_string()
                )
            );
        } else if let Some(recovery) = self.recovery.as_ref() {
            recovery.release(&mut self.transaction_dir);
        }
    }
}

pub(in crate::store) fn stage_plugin_uninstall(store: &PluginStore, path: &Path, remote_id: Option<&str>) -> Result<PendingPluginUninstall, PluginStoreError> {
    let entry_lock = try_lock_plugin_cache_entry(path)
        .map_err(|err| PluginStoreError::io("plugin cache entry is busy or unavailable", err))?;
    store.recover_under_entry_lock(path)
        .map_err(|err| PluginStoreError::io("failed to recover plugin transaction", err))?;
    // Remote and local installations share a Windows cache namespace. Check
    // the recovered publication under the same lock that owns the rename.
    let present = plugin_path_exists(path)
        .map_err(|err| PluginStoreError::io("failed to inspect plugin cache entry before removal", err))?;
    if !present || (remote_id.is_some() && crate::store::read_remote_plugin_install_metadata_at(
        &path.join(crate::store::REMOTE_PLUGIN_INSTALL_METADATA_FILE),
    )?.as_deref() != remote_id) {
        return Ok(PendingPluginUninstall {
            target_root: path.to_path_buf(),
            backup_root: None,
            transaction_dir: None,
            committed: false,
            _entry_lock: entry_lock,
            recovery: None,
        });
    }
    let parent = path.parent().ok_or_else(|| {
        PluginStoreError::Invalid(format!(
            "plugin cache path has no parent: {}",
            path.display()
        ))
    })?;
    let transaction_dir = tempfile::Builder::new()
        .prefix(UNINSTALL_TRANSACTION_PREFIX)
        .tempdir_in(parent)
        .map_err(|err| {
            PluginStoreError::io("failed to create plugin uninstall staging directory", err)
        })?;
    let backup_root = transaction_dir.path().join("removed-plugin-root");
    let recovery = TransactionRecovery::begin(
        path, transaction_dir.path(), TransactionPhase::Uninstalling, true,
    ).map_err(|err| PluginStoreError::io("failed to record plugin uninstall intent", err))?;
    if let Err(err) = fs::rename(path, &backup_root) {
        recovery.release(&mut Some(transaction_dir));
        return Err(PluginStoreError::io("failed to stage plugin cache removal", err));
    }
    Ok(PendingPluginUninstall {
        target_root: path.to_path_buf(),
        backup_root: Some(backup_root),
        transaction_dir: Some(transaction_dir),
        committed: false,
        _entry_lock: entry_lock,
        recovery: Some(recovery),
    })
}
