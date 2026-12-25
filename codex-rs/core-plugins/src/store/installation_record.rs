//! Owns the record that identifies a committed installation with its source.

use std::fs;
use std::io::Read;
use std::io;

use codex_file_system::write_bytes_atomically;
use codex_plugin::PluginId;
use codex_utils_absolute_path::AbsolutePathBuf;
use serde::Deserialize;
use serde::Serialize;

use super::INSTALL_OWNER_FILE;
use super::MAX_PLUGIN_INSTALL_METADATA_BYTES;
use super::PLUGIN_INSTALL_METADATA_FILE;
use super::PluginStore;
use super::PluginStoreError;
use super::try_lock_plugin_cache_entry;

const INSTALLATION_IDENTITY_UNREADABLE: &str = "failed to read plugin installation identity";
pub(super) const INSTALLATION_IDENTITY_TOO_LARGE: &str = "plugin installation identity is too large";

/// Stored in the same publication as the plugin files, not a parallel cache registry.
#[derive(Debug, Serialize, Deserialize)]
pub(super) struct PluginInstallMetadata {
    pub(super) publication_id: String,
    #[serde(default)]
    pub(super) marketplace_source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) plugin_source_revision: Option<String>,
}

impl PluginInstallMetadata {
    fn installation_identity(&self) -> Result<String, PluginStoreError> {
        #[derive(Serialize)]
        struct Publication<'a> {
            publication_id: &'a str,
            marketplace_source: Option<&'a str>,
        }

        // Acquisition provenance can advance for an identical tree. It is
        // not part of the effective publication observed by MCP.
        serde_json::to_string(&Publication {
            publication_id: &self.publication_id,
            marketplace_source: self.marketplace_source.as_deref(),
        })
        .map_err(installation_identity_invalid)
    }
}

pub(crate) struct PluginReadLease {
    pub(crate) root: Option<AbsolutePathBuf>,
    pub(crate) installation_id: Option<String>,
    marketplace_source: Option<String>,
    plugin_source_revision: Option<String>,
    _entry_lock: fs::File,
}

impl PluginReadLease {
    pub(crate) fn has_local_source(&self) -> bool {
        self.marketplace_source.is_some() || self.plugin_source_revision.is_some()
    }

    pub(crate) fn plugin_source_revision(&self) -> Option<&str> {
        self.plugin_source_revision.as_deref()
    }

    pub(crate) fn matches_publication(&self, publication_id: &str) -> bool {
        self.installation_id.as_deref()
            .and_then(|record| serde_json::from_str::<PluginInstallMetadata>(record).ok())
            .is_some_and(|record| record.publication_id == publication_id)
    }

    pub(crate) fn matches_marketplace_source(&self, expected: &str) -> bool {
        self.marketplace_source.as_deref().is_some_and(|recorded| {
            recorded == expected
                || crate::installed_marketplaces::metadata::recorded_git_marketplace_source_matches(
                    recorded, expected,
                )
        })
    }
}

impl PluginStore {
    /// Hold the existing entry owner's shared lease across all capability reads.
    /// A pending/failed commit is never a committed installation.
    pub(crate) fn read_plugin(&self, plugin_id: &PluginId) -> Result<PluginReadLease, PluginStoreError> {
        let base = self.plugin_base_root(plugin_id);
        let entry_lock = self.lock_committed_plugin(&base)?;
        let root = self.active_version_under_entry_lock(plugin_id)
            .map(|version| self.plugin_root(plugin_id, &version));
        let metadata_path = base.join(PLUGIN_INSTALL_METADATA_FILE);
        let contents = match fs::File::open(metadata_path.as_path()) {
            Ok(file) => {
                let mut contents = String::new();
                file.take(MAX_PLUGIN_INSTALL_METADATA_BYTES as u64 + 1).read_to_string(&mut contents)
                    .map_err(|err| PluginStoreError::io(INSTALLATION_IDENTITY_UNREADABLE, err))?;
                if contents.len() > MAX_PLUGIN_INSTALL_METADATA_BYTES {
                    return Err(PluginStoreError::Invalid(INSTALLATION_IDENTITY_TOO_LARGE.to_string()));
                }
                Some(contents)
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => None,
            Err(err) => return Err(PluginStoreError::io(INSTALLATION_IDENTITY_UNREADABLE, err)),
        };
        let metadata = contents.as_deref().map(serde_json::from_str::<PluginInstallMetadata>)
            .transpose().map_err(installation_identity_invalid)?;
        if metadata.as_ref().is_some_and(|metadata| metadata.publication_id.is_empty()) {
            return Err(PluginStoreError::Invalid("empty plugin installation identity".to_string()));
        }
        let installation_id = metadata.as_ref()
            .map(PluginInstallMetadata::installation_identity)
            .transpose()?;
        let (marketplace_source, plugin_source_revision) = metadata
            .map(|metadata| (metadata.marketplace_source, metadata.plugin_source_revision))
            .unwrap_or_default();
        Ok(PluginReadLease {
            root, installation_id,
            marketplace_source,
            plugin_source_revision,
            _entry_lock: entry_lock,
        })
    }

    /// Backfill or advance artifact provenance after the caller compared the
    /// staged and committed trees. A concurrent publication invalidates that
    /// comparison, so never update a different installation's metadata.
    pub(crate) fn record_plugin_source_revision_if_current(
        &self,
        plugin_id: &PluginId,
        expected_installation: &str,
        revision: &str,
    ) -> Result<bool, PluginStoreError> {
        let base = self.plugin_base_root(plugin_id);
        let _entry_lock = match try_lock_plugin_cache_entry(base.as_path()) {
            Ok(lock) => lock,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(false),
            Err(error) => return Err(PluginStoreError::io("failed to lock plugin provenance", error)),
        };
        self.recover_under_entry_lock(base.as_path())
            .map_err(|err| PluginStoreError::io(super::TRANSACTION_NOT_RECOVERED, err))?;
        if base.join(INSTALL_OWNER_FILE).as_path().try_exists()
            .map_err(|err| PluginStoreError::io(super::PUBLICATION_STATE_NOT_INSPECTED, err))?
        {
            return Ok(false);
        }
        let path = base.join(PLUGIN_INSTALL_METADATA_FILE);
        let mut current = Vec::new();
        match fs::File::open(path.as_path()) {
            Ok(file) => file.take(MAX_PLUGIN_INSTALL_METADATA_BYTES as u64 + 1)
                .read_to_end(&mut current)
                .map_err(|err| PluginStoreError::io("failed to recheck plugin provenance", err))?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(PluginStoreError::io("failed to open plugin provenance", error)),
        };
        if current.len() > MAX_PLUGIN_INSTALL_METADATA_BYTES {
            return Ok(false);
        }
        let mut metadata: PluginInstallMetadata = serde_json::from_slice(&current)
            .map_err(|err| PluginStoreError::Invalid(format!("invalid plugin provenance: {err}")))?;
        if metadata.installation_identity()? != expected_installation {
            return Ok(false);
        }
        if metadata.plugin_source_revision.as_deref() == Some(revision) {
            return Ok(true);
        }
        metadata.plugin_source_revision = Some(revision.to_string());
        let bytes = serde_json::to_vec(&metadata)
            .map_err(|err| PluginStoreError::Invalid(format!("failed to serialize plugin provenance: {err}")))?;
        // Keep the sidecar inside the bound enforced by read_plugin.
        if bytes.len() > MAX_PLUGIN_INSTALL_METADATA_BYTES {
            return Ok(false);
        }
        write_bytes_atomically(path.as_path(), &bytes)
            .map_err(|err| PluginStoreError::io("failed to update plugin provenance", err))?;
        Ok(true)
    }
}

fn installation_identity_invalid(err: serde_json::Error) -> PluginStoreError {
    PluginStoreError::Invalid(format!("invalid plugin installation identity: {err}"))
}
