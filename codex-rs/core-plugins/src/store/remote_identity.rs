//! Owns the file that links an installation to its remote plugin id.

use std::fs;
use std::io;
use std::path::Path;

use codex_file_system::write_bytes_atomically;
use codex_plugin::PluginId;
use codex_utils_absolute_path::AbsolutePathBuf;
use serde::Deserialize;
use serde::Serialize;

use crate::manifest::load_plugin_manifest;
use super::PluginReadLease;
use super::PluginStore;
use super::PluginStoreError;
use super::REMOTE_PLUGIN_INSTALL_METADATA_FILE;
use super::plugin_version::DEFAULT_PLUGIN_VERSION;

const REMOTE_PLUGIN_ID_BLANK: &str = "invalid remote plugin install metadata: remote plugin id must not be blank";

const REMOTE_PLUGIN_INSTALL_METADATA_SCHEMA_VERSION: u8 = 1;

#[derive(Debug, Deserialize, Serialize)]
struct RemotePluginInstallMetadata {
    schema_version: u8,
    remote_plugin_id: String,
}

impl PluginReadLease {
    /// The entry lock keeps this version active. A sidecar alone never identifies an installation.
    pub(crate) fn remote_plugin_id(&self) -> Result<Option<String>, PluginStoreError> {
        let Some(root) = &self.root else {
            return Ok(None);
        };
        let base = root.as_path().parent()
            .ok_or_else(|| super::cache_path_without_parent(root.as_path()))?;
        read_remote_plugin_install_metadata_at(&base.join(REMOTE_PLUGIN_INSTALL_METADATA_FILE))
    }
}

impl PluginStore {
    pub(crate) fn committed_remote_plugin_id(
        &self,
        plugin_id: &PluginId,
    ) -> Result<Option<String>, PluginStoreError> {
        let _lease = self.lock_committed_plugin(&self.plugin_base_root(plugin_id))?;
        self.remote_plugin_id(plugin_id)
    }

    /// Read the installed version and remote identity from one committed local
    /// publication. This lookup is advisory; busy or unavailable is not a version.
    pub fn committed_remote_local_version(
        &self,
        plugin_id: &PluginId,
        expected_remote_id: Option<&str>,
    ) -> Option<String> {
        let lease = self.read_plugin(plugin_id).ok()?;
        if lease.has_local_source() { return None; }
        let version = lease.root.as_ref()?.as_path().file_name()?.to_str()?.to_owned();
        if let Some(stored_id) = lease.remote_plugin_id().ok()?
            && Some(stored_id.as_str()) != expected_remote_id
        {
            return None;
        }
        let root = self.plugin_root(plugin_id, &version);
        let manifest = load_plugin_manifest(root.as_path())?;
        if manifest.name != plugin_id.plugin_name() {
            return None;
        }
        // A plugin manifest can omit its version.
        manifest
            .version
            .or_else(|| (version != DEFAULT_PLUGIN_VERSION).then_some(version))
    }

    /// The caller may already own mutation authority for this entry. Use
    /// committed_remote_plugin_id for unleased observers.
    pub fn remote_plugin_id(
        &self,
        plugin_id: &PluginId,
    ) -> Result<Option<String>, PluginStoreError> {
        if self.active_version_under_entry_lock(plugin_id).is_none() {
            return Ok(None);
        }
        self.read_remote_plugin_install_metadata(plugin_id)
    }

    fn read_remote_plugin_install_metadata(
        &self,
        plugin_id: &PluginId,
    ) -> Result<Option<String>, PluginStoreError> {
        let path = self.remote_plugin_install_metadata_path(plugin_id);
        read_remote_plugin_install_metadata_at(path.as_path())
    }

    pub fn write_remote_plugin_id(
        &self,
        plugin_id: &PluginId,
        remote_plugin_id: &str,
    ) -> Result<(), PluginStoreError> {
        if self.active_version_under_entry_lock(plugin_id).is_none() {
            return Err(PluginStoreError::Invalid(format!(
                "cannot write remote identity for uninstalled plugin `{}`",
                plugin_id.as_key()
            )));
        }
        let remote_plugin_id = remote_plugin_id.trim();
        if remote_plugin_id.is_empty() {
            return Err(PluginStoreError::Invalid(
                REMOTE_PLUGIN_ID_BLANK.to_string(),
            ));
        }
        let path = self.remote_plugin_install_metadata_path(plugin_id);
        let mut contents = serde_json::to_vec_pretty(&RemotePluginInstallMetadata {
            schema_version: REMOTE_PLUGIN_INSTALL_METADATA_SCHEMA_VERSION,
            remote_plugin_id: remote_plugin_id.to_string(),
        })
        .map_err(|err| {
            PluginStoreError::Invalid(format!(
                "failed to serialize remote plugin install metadata: {err}"
            ))
        })?;
        contents.push(b'\n');
        write_bytes_atomically(path.as_path(), &contents).map_err(|err| {
            PluginStoreError::io("failed to write remote plugin install metadata", err)
        })?;
        Ok(())
    }

    fn remote_plugin_install_metadata_path(&self, plugin_id: &PluginId) -> AbsolutePathBuf {
        self.plugin_base_root(plugin_id)
            .join(REMOTE_PLUGIN_INSTALL_METADATA_FILE)
    }
}

/// Inspect only while holding the recovered cache entry's publication lock.
pub(crate) fn is_remote_publication(base: &Path) -> Result<bool, PluginStoreError> {
    Ok(read_remote_plugin_install_metadata_at(&base.join(REMOTE_PLUGIN_INSTALL_METADATA_FILE))?.is_some())
}

pub(super) fn read_remote_plugin_install_metadata_at(path: &Path) -> Result<Option<String>, PluginStoreError> {
    let contents = match fs::read_to_string(path) {
        Ok(contents) => contents,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(PluginStoreError::io(
                "failed to read remote plugin install metadata",
                err,
            ));
        }
    };
    let metadata: RemotePluginInstallMetadata =
        serde_json::from_str(&contents).map_err(|err| {
            PluginStoreError::Invalid(format!(
                "failed to parse remote plugin install metadata: {err}"
            ))
        })?;
    if metadata.schema_version != REMOTE_PLUGIN_INSTALL_METADATA_SCHEMA_VERSION {
        return Err(PluginStoreError::Invalid(format!(
            "unsupported remote plugin install metadata schema version: {}",
            metadata.schema_version
        )));
    }
    let remote_plugin_id = metadata.remote_plugin_id.trim();
    if remote_plugin_id.is_empty() {
        return Err(PluginStoreError::Invalid(
            REMOTE_PLUGIN_ID_BLANK.to_string(),
        ));
    }
    Ok(Some(remote_plugin_id.to_string()))
}
