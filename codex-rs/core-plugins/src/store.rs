use crate::manifest::PluginManifest;
use crate::manifest::load_plugin_manifest;
use crate::manifest::parse_plugin_manifest;
use codex_file_system::write_bytes_atomically;
use codex_plugin::PluginId;
use codex_plugin::find_plugin_manifest_path;
use codex_utils_absolute_path::AbsolutePathBuf;
use semver::Version;
use serde::Deserialize;
use serde::Serialize;
use serde_json::Value as JsonValue;
use std::cmp::Ordering;
use std::fs;
use std::io;
use std::io::Read;
use std::path::Path;
use std::path::PathBuf;

mod publication;
mod recovery;

pub(crate) use publication::MAX_LOCAL_PLUGIN_SOURCE_BYTES;
pub(crate) use publication::MAX_LOCAL_PLUGIN_SOURCE_DEPTH;
pub(crate) use publication::MAX_LOCAL_PLUGIN_SOURCE_ENTRIES;
pub(crate) use publication::PendingPluginInstall;
pub(crate) use publication::PendingPluginUninstall;
use publication::replace_plugin_root_atomically;
use publication::stage_plugin_uninstall;
pub(crate) use recovery::plugin_cache_entry_from_transaction_record;
use recovery::plugin_path_exists;
pub(crate) use recovery::recover_plugin_cache_entry;
use recovery::transaction_record_path;

pub const DEFAULT_PLUGIN_VERSION: &str = "local";
pub const PLUGINS_CACHE_DIR: &str = "plugins/cache";
pub const PLUGINS_DATA_DIR: &str = "plugins/data";
const REMOTE_PLUGIN_INSTALL_METADATA_FILE: &str = ".codex-remote-plugin-install.json";
const REMOTE_PLUGIN_INSTALL_METADATA_SCHEMA_VERSION: u8 = 1;
const INSTALL_OWNER_FILE: &str = ".codex-install-owner";
const PLUGIN_INSTALL_METADATA_FILE: &str = ".codex-plugin-install.json";
const MAX_PLUGIN_INSTALL_METADATA_BYTES: usize = 65_536;

/// Stored in the same publication as the plugin files, not a parallel cache registry.
#[derive(Debug, Serialize, Deserialize)]
struct PluginInstallMetadata {
    publication_id: String,
    #[serde(default)]
    marketplace_source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    plugin_source_revision: Option<String>,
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
        .map_err(|err| PluginStoreError::Invalid(format!("invalid plugin installation identity: {err}")))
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

/// Whether an entry beside plugin cache roots is reserved store state (a live transaction, or
/// one preserved after a failed rollback) rather than a plugin cache root.
pub(crate) fn is_reserved_plugin_cache_entry(file_name: &str) -> bool {
    file_name.starts_with('.')
}

#[derive(Debug, Deserialize, Serialize)]
struct RemotePluginInstallMetadata {
    schema_version: u8,
    remote_plugin_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginInstallResult {
    pub plugin_id: PluginId,
    pub plugin_version: String,
    pub installed_path: AbsolutePathBuf,
}

pub(crate) struct RetiredPluginRoot {
    base: PathBuf,
    _transaction_dir: tempfile::TempDir,
}

impl RetiredPluginRoot {
    pub(crate) fn active_root(&self) -> Option<AbsolutePathBuf> {
        let version = active_plugin_version_in(&self.base)?;
        AbsolutePathBuf::try_from(self.base.join(version)).ok()
    }

    pub(crate) fn remote_plugin_id(&self) -> Result<Option<String>, PluginStoreError> {
        read_remote_plugin_install_metadata_at(&self.base.join(REMOTE_PLUGIN_INSTALL_METADATA_FILE))
    }
}

#[derive(Debug, Clone)]
pub struct PluginStore {
    codex_home: AbsolutePathBuf,
    root: AbsolutePathBuf,
    data_root: AbsolutePathBuf,
}

#[derive(Clone, Copy)]
enum InstallManifest<'a> {
    OnDisk,
    Fallback(&'a str),
}

impl PluginStore {
    pub fn new(codex_home: PathBuf) -> Self {
        Self::try_new(codex_home)
            .unwrap_or_else(|err| panic!("plugin cache root should be absolute: {err}"))
    }

    pub fn try_new(codex_home: PathBuf) -> Result<Self, PluginStoreError> {
        let root = AbsolutePathBuf::from_absolute_path_checked(codex_home.join(PLUGINS_CACHE_DIR))
            .map_err(|err| PluginStoreError::io("failed to resolve plugin cache root", err))?;
        let data_root =
            AbsolutePathBuf::from_absolute_path_checked(codex_home.join(PLUGINS_DATA_DIR))
                .map_err(|err| PluginStoreError::io("failed to resolve plugin data root", err))?;
        let codex_home = AbsolutePathBuf::from_absolute_path_checked(codex_home)
            .map_err(|err| PluginStoreError::io("failed to resolve Codex home", err))?;

        Ok(Self {
            codex_home,
            root,
            data_root,
        })
    }

    pub fn root(&self) -> &AbsolutePathBuf {
        &self.root
    }

    pub(crate) fn codex_home(&self) -> &AbsolutePathBuf {
        &self.codex_home
    }

    pub fn plugin_base_root(&self, plugin_id: &PluginId) -> AbsolutePathBuf {
        self.root
            .join(plugin_id.marketplace_name())
            .join(plugin_id.plugin_name())
    }

    pub fn plugin_root(&self, plugin_id: &PluginId, plugin_version: &str) -> AbsolutePathBuf {
        self.plugin_base_root(plugin_id).join(plugin_version)
    }

    pub fn plugin_data_root(&self, plugin_id: &PluginId) -> AbsolutePathBuf {
        self.data_root
            .join(plugin_id.marketplace_name())
            .join(plugin_id.plugin_name())
    }

    pub fn active_plugin_version(&self, plugin_id: &PluginId) -> Option<String> {
        let _lease = self.lock_committed_plugin(&self.plugin_base_root(plugin_id)).ok()?;
        self.active_version_under_entry_lock(plugin_id)
    }

    pub(crate) fn active_version_under_entry_lock(&self, plugin_id: &PluginId) -> Option<String> {
        active_plugin_version_in(self.plugin_base_root(plugin_id).as_path())
    }

    pub(crate) fn recover_under_entry_lock(&self, target: &Path) -> io::Result<()> {
        recover_plugin_cache_entry(self.codex_home.as_path(), target)
    }

    pub fn active_plugin_root(&self, plugin_id: &PluginId) -> Option<AbsolutePathBuf> {
        self.active_plugin_version(plugin_id)
            .map(|plugin_version| self.plugin_root(plugin_id, &plugin_version))
    }

    fn lock_committed_plugin(&self, base: &AbsolutePathBuf) -> Result<fs::File, PluginStoreError> {
        let busy = |err| PluginStoreError::io("plugin cache entry is busy or unavailable", err);
        let entry_lock = try_read_plugin_cache_entry(base.as_path()).map_err(busy)?;
        let record = transaction_record_path(base.as_path())
            .map_err(|err| PluginStoreError::io("failed to locate plugin transaction", err))?;
        let entry_lock = if plugin_path_exists(&record)
            .map_err(|err| PluginStoreError::io("failed to inspect plugin transaction", err))?
        {
            // Lock upgrades are not atomic. Reread the record under exclusive
            // ownership, and retain that lease for this first recovered read.
            drop(entry_lock);
            let exclusive = try_lock_plugin_cache_entry(base.as_path()).map_err(busy)?;
            self.recover_under_entry_lock(base.as_path())
                .map_err(|err| PluginStoreError::io("failed to recover plugin transaction", err))?;
            exclusive
        } else {
            entry_lock
        };
        if base.join(INSTALL_OWNER_FILE).as_path().try_exists()
            .map_err(|err| PluginStoreError::io("failed to inspect plugin publication state", err))? {
            return Err(PluginStoreError::Invalid("plugin installation is not committed; reinstall the plugin".to_string()));
        }
        Ok(entry_lock)
    }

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
                    .map_err(|err| PluginStoreError::io("failed to read plugin installation identity", err))?;
                if contents.len() > MAX_PLUGIN_INSTALL_METADATA_BYTES {
                    return Err(PluginStoreError::Invalid("plugin installation identity is too large".to_string()));
                }
                Some(contents)
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => None,
            Err(err) => return Err(PluginStoreError::io("failed to read plugin installation identity", err)),
        };
        let metadata = contents.as_deref().map(serde_json::from_str::<PluginInstallMetadata>)
            .transpose().map_err(|err| PluginStoreError::Invalid(format!("invalid plugin installation identity: {err}")))?;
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
            .map_err(|err| PluginStoreError::io("failed to recover plugin transaction", err))?;
        if base.join(INSTALL_OWNER_FILE).as_path().try_exists()
            .map_err(|err| PluginStoreError::io("failed to inspect plugin publication state", err))?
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
        if let Some(stored_id) = self.read_remote_plugin_install_metadata(plugin_id).ok()?
            && Some(stored_id.as_str()) != expected_remote_id
        {
            return None;
        }
        let root = self.plugin_root(plugin_id, &version);
        let manifest = load_plugin_manifest(root.as_path())?;
        if manifest.name != plugin_id.plugin_name() {
            return None;
        }
        // Legacy cache entries can omit manifest.version.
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
                "invalid remote plugin install metadata: remote plugin id must not be blank"
                    .to_string(),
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

    pub fn install(
        &self,
        source_path: AbsolutePathBuf,
        plugin_id: PluginId,
    ) -> Result<PluginInstallResult, PluginStoreError> {
        self.begin_install(source_path, plugin_id)
            .and_then(PendingPluginInstall::commit)
    }

    pub(crate) fn begin_install(
        &self,
        source_path: AbsolutePathBuf,
        plugin_id: PluginId,
    ) -> Result<PendingPluginInstall, PluginStoreError> {
        self.begin_install_with_manifest(source_path, plugin_id, InstallManifest::OnDisk)
    }

    pub(crate) fn begin_install_with_fallback_manifest(
        &self,
        source_path: AbsolutePathBuf,
        plugin_id: PluginId,
        manifest_contents: &str,
    ) -> Result<PendingPluginInstall, PluginStoreError> {
        self.begin_install_with_manifest(
            source_path,
            plugin_id,
            InstallManifest::Fallback(manifest_contents),
        )
    }

    pub fn install_with_version(
        &self,
        source_path: AbsolutePathBuf,
        plugin_id: PluginId,
        plugin_version: String,
    ) -> Result<PluginInstallResult, PluginStoreError> {
        self.begin_install_with_version(source_path, plugin_id, plugin_version)
            .and_then(PendingPluginInstall::commit)
    }

    pub(crate) fn begin_install_with_version(
        &self,
        source_path: AbsolutePathBuf,
        plugin_id: PluginId,
        plugin_version: String,
    ) -> Result<PendingPluginInstall, PluginStoreError> {
        self.begin_install_with_version_and_manifest(
            source_path,
            plugin_id,
            Some(plugin_version),
            InstallManifest::OnDisk,
            None,
            || Ok(()),
        )
    }

    /// Adopt an already validated, exclusively owned archive extraction. Local
    /// and marketplace sources use the separate borrowing/copying path.
    pub(crate) fn begin_install_from_extracted_bundle<G>(
        &self,
        source_path: AbsolutePathBuf,
        extraction: tempfile::TempDir,
        plugin_id: PluginId,
        plugin_version: String,
        before_publication: impl FnOnce() -> Result<G, PluginStoreError>,
    ) -> Result<PendingPluginInstall<G>, PluginStoreError> {
        let target = self.plugin_base_root(&plugin_id);
        self.begin_install_with_version_and_manifest(
            source_path,
            plugin_id,
            Some(plugin_version),
            InstallManifest::OnDisk,
            Some(extraction),
            || {
                let guard = before_publication()?;
                if target.as_path().try_exists()
                    .map_err(|err| PluginStoreError::io("failed to inspect plugin cache entry", err))?
                    && !is_remote_publication(target.as_path())?
                {
                    return Err(PluginStoreError::Invalid(
                        "cannot replace a local or unverified plugin with a remote bundle".to_string(),
                    ));
                }
                Ok(guard)
            },
        )
    }


    pub(crate) fn begin_install_with_version_and_fallback_manifest(
        &self,
        source_path: AbsolutePathBuf,
        plugin_id: PluginId,
        plugin_version: String,
        manifest_contents: &str,
    ) -> Result<PendingPluginInstall, PluginStoreError> {
        self.begin_install_with_version_and_manifest(
            source_path,
            plugin_id,
            Some(plugin_version),
            InstallManifest::Fallback(manifest_contents),
            None,
            || Ok(()),
        )
    }

    fn begin_install_with_manifest(
        &self,
        source_path: AbsolutePathBuf,
        plugin_id: PluginId,
        manifest: InstallManifest<'_>,
    ) -> Result<PendingPluginInstall, PluginStoreError> {
        self.begin_install_with_version_and_manifest(
            source_path,
            plugin_id,
            None,
            manifest,
            None,
            || Ok(()),
        )
    }

    fn begin_install_with_version_and_manifest<G>(
        &self,
        source_path: AbsolutePathBuf,
        plugin_id: PluginId,
        plugin_version: Option<String>,
        manifest: InstallManifest<'_>,
        extraction: Option<tempfile::TempDir>,
        before_publication: impl FnOnce() -> Result<G, PluginStoreError>,
    ) -> Result<PendingPluginInstall<G>, PluginStoreError> {
        let target_root = self.plugin_base_root(&plugin_id);
        if !source_path.as_path().is_dir() && source_path.as_path().starts_with(target_root.as_path()) {
            // A killed self-replacement may have left the incoming source in
            // the previous root. Recover it before rejecting the missing path.
            let _lease = self.lock_committed_plugin(&target_root)?;
        }
        if !source_path.as_path().is_dir() {
            return Err(PluginStoreError::Invalid(format!(
                "plugin source path is not a directory: {}",
                source_path.display()
            )));
        }

        replace_plugin_root_atomically(
            source_path.as_path(),
            extraction,
            self,
            target_root.as_path(),
            manifest,
            plugin_id,
            plugin_version,
            before_publication,
        )
    }

    pub fn uninstall(&self, plugin_id: &PluginId) -> Result<(), PluginStoreError> {
        self.begin_uninstall(plugin_id)
            .and_then(PendingPluginUninstall::commit)
    }

    pub(crate) fn uninstall_remote(
        &self, plugin_id: &PluginId, remote_id: &str,
    ) -> Result<(), PluginStoreError> {
        stage_plugin_uninstall(self, self.plugin_base_root(plugin_id).as_path(), Some(remote_id))?
            .commit()
    }

    pub(crate) fn begin_uninstall(
        &self,
        plugin_id: &PluginId,
    ) -> Result<PendingPluginUninstall, PluginStoreError> {
        stage_plugin_uninstall(self, self.plugin_base_root(plugin_id).as_path(), None)
    }

    fn remote_plugin_install_metadata_path(&self, plugin_id: &PluginId) -> AbsolutePathBuf {
        self.plugin_base_root(plugin_id)
            .join(REMOTE_PLUGIN_INSTALL_METADATA_FILE)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum PluginStoreError {
    #[error("{context}: {source}")]
    Io {
        context: &'static str,
        #[source]
        source: io::Error,
    },

    #[error("{0}")]
    Invalid(String),
}

impl PluginStoreError {
    fn io(context: &'static str, source: io::Error) -> Self {
        Self::Io { context, source }
    }

    pub(crate) fn sub_error_type(&self) -> Option<String> {
        match self {
            Self::Io { context, .. } => Some(error_context_sub_error_type(context)),
            Self::Invalid(_) => None,
        }
    }
}

pub(crate) fn error_context_sub_error_type(context: &str) -> String {
    context.to_ascii_lowercase().replace(' ', "_")
}

pub fn plugin_version_for_source(source_path: &Path) -> Result<String, PluginStoreError> {
    plugin_version_for_install_manifest(source_path, InstallManifest::OnDisk)
}

pub(crate) fn plugin_version_for_source_with_fallback_manifest(
    source_path: &Path,
    manifest_contents: &str,
) -> Result<String, PluginStoreError> {
    let manifest =
        resolve_install_manifest(source_path, InstallManifest::Fallback(manifest_contents));
    plugin_version_for_install_manifest(source_path, manifest)
}

fn resolve_install_manifest<'a>(
    source_path: &Path,
    manifest: InstallManifest<'a>,
) -> InstallManifest<'a> {
    // A real plugin manifest always wins. The fallback only fills the gap for marketplace
    // sources that cannot be changed in place because they may be user-owned directories.
    match manifest {
        InstallManifest::Fallback(_) if find_plugin_manifest_path(source_path).is_some() => {
            InstallManifest::OnDisk
        }
        manifest => manifest,
    }
}

fn plugin_version_for_install_manifest(
    source_path: &Path,
    manifest: InstallManifest<'_>,
) -> Result<String, PluginStoreError> {
    let plugin_version = plugin_manifest_version_for_source(source_path, manifest)?
        .unwrap_or_else(|| DEFAULT_PLUGIN_VERSION.to_string());
    validate_plugin_version_segment(&plugin_version).map_err(PluginStoreError::Invalid)?;
    Ok(plugin_version)
}

pub fn validate_plugin_version_segment(plugin_version: &str) -> Result<(), String> {
    if [REMOTE_PLUGIN_INSTALL_METADATA_FILE, PLUGIN_INSTALL_METADATA_FILE, INSTALL_OWNER_FILE]
        .iter().any(|reserved| plugin_version.eq_ignore_ascii_case(reserved)) {
        return Err(
            "invalid plugin version: reserved install metadata filename".to_string(),
        );
    }
    if plugin_version.is_empty() {
        return Err("invalid plugin version: must not be empty".to_string());
    }
    if matches!(plugin_version, "." | "..") {
        return Err("invalid plugin version: path traversal is not allowed".to_string());
    }
    if !plugin_version
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.' | '+'))
    {
        return Err(
            "invalid plugin version: only ASCII letters, digits, `.`, `+`, `_`, and `-` are allowed"
                .to_string(),
        );
    }
    Ok(())
}

fn plugin_manifest_for_source_at(
    source_path: &Path,
    canonical_source: &Path,
    manifest: InstallManifest<'_>,
) -> Result<PluginManifest, PluginStoreError> {
    let (path, contents) = match manifest {
        InstallManifest::OnDisk => {
            let path = find_plugin_manifest_path(canonical_source)
                .ok_or_else(|| PluginStoreError::Invalid("missing plugin.json".to_string()))?;
            let contents = crate::manifest::read_manifest_text(&path)
                .map_err(|err| PluginStoreError::io("failed to read plugin.json", err))?;
            (path, contents)
        }
        InstallManifest::Fallback(contents) => {
            if contents.len() > crate::manifest::MAX_MANIFEST_BYTES {
                return Err(PluginStoreError::Invalid("fallback plugin manifest exceeds size limit".to_string()));
            }
            (canonical_source.join(".codex-plugin/plugin.json"), contents.to_string())
        }
    };
    parse_plugin_manifest(source_path, &path, &contents)
        .map_err(|err| PluginStoreError::Invalid(format!("failed to parse plugin.json: {err}")))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawPluginManifestVersion {
    #[serde(default)]
    version: Option<JsonValue>,
}

fn plugin_manifest_version_for_source(
    source_path: &Path,
    manifest: InstallManifest<'_>,
) -> Result<Option<String>, PluginStoreError> {
    let contents = match manifest {
        InstallManifest::OnDisk => {
            let manifest_path = find_plugin_manifest_path(source_path)
                .ok_or_else(|| PluginStoreError::Invalid("missing plugin.json".to_string()))?;
            crate::manifest::read_manifest_text(&manifest_path)
                .map_err(|err| PluginStoreError::io("failed to read plugin.json", err))?
        }
        InstallManifest::Fallback(contents) => contents.to_string(),
    };
    plugin_manifest_version_from_text(&contents)
}

fn plugin_manifest_version_from_text(contents: &str) -> Result<Option<String>, PluginStoreError> {
    let manifest: RawPluginManifestVersion = serde_json::from_str(contents)
        .map_err(|err| PluginStoreError::Invalid(format!("failed to parse plugin.json: {err}")))?;
    let Some(version) = manifest.version else {
        return Ok(None);
    };
    let Some(version) = version.as_str() else {
        return Err(PluginStoreError::Invalid(
            "invalid plugin version in plugin.json: expected string".to_string(),
        ));
    };
    let version = version.trim();
    if version.is_empty() {
        return Err(PluginStoreError::Invalid(
            "invalid plugin version in plugin.json: must not be blank".to_string(),
        ));
    }
    Ok(Some(version.to_string()))
}

/// Stable per-entry ownership. Never unlink the lock file: another process may
/// still have its inode open. Nonblocking acquisition also avoids config/cache
/// lock-order waits and leaves unrelated plugin keys independent.
pub(crate) fn try_lock_plugin_cache_entry(target_root: &Path) -> io::Result<fs::File> {
    let file = open_plugin_cache_entry_lock(target_root)?;
    file.try_lock().map_err(io::Error::from)?;
    Ok(file)
}

fn try_read_plugin_cache_entry(target_root: &Path) -> io::Result<fs::File> {
    let file = open_plugin_cache_entry_lock(target_root)?;
    file.try_lock_shared().map_err(io::Error::from)?;
    Ok(file)
}

fn open_plugin_cache_entry_lock(target_root: &Path) -> io::Result<fs::File> {
    let parent = target_root
        .parent()
        .ok_or_else(|| io::Error::other("plugin cache entry has no parent"))?;
    fs::create_dir_all(parent)?;
    let parent = fs::canonicalize(parent)?;
    let name = target_root
        .file_name()
        .ok_or_else(|| io::Error::other("plugin cache entry has no name"))?;
    let mut lock_name = std::ffi::OsString::from(".plugin-lock-");
    lock_name.push(name);
    let file = fs::File::options()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(parent.join(lock_name))?;
    Ok(file)
}

fn active_plugin_version_in(base: &Path) -> Option<String> {
    let entries = fs::read_dir(base).ok()?;
    select_active_plugin_version(entries.map(|entry| {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            return Ok(None);
        }
        Ok(entry.file_name().into_string().ok())
    }))
}

/// Inspect only while holding the recovered cache entry's publication lock.
pub(crate) fn is_remote_publication(base: &Path) -> Result<bool, PluginStoreError> {
    Ok(read_remote_plugin_install_metadata_at(&base.join(REMOTE_PLUGIN_INSTALL_METADATA_FILE))?.is_some())
}

fn read_remote_plugin_install_metadata_at(path: &Path) -> Result<Option<String>, PluginStoreError> {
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
            "invalid remote plugin install metadata: remote plugin id must not be blank"
                .to_string(),
        ));
    }
    Ok(Some(remote_plugin_id.to_string()))
}

// Choose an active version only after successfully inspecting every directory entry.
fn select_active_plugin_version(
    entries: impl IntoIterator<Item = io::Result<Option<String>>>,
) -> Option<String> {
    let mut selected: Option<String> = None;
    for entry in entries {
        if let Some(version) = entry.ok()?
            && validate_plugin_version_segment(&version).is_ok()
            && (version == DEFAULT_PLUGIN_VERSION
                || selected.as_deref().is_none_or(|previous| {
                    previous != DEFAULT_PLUGIN_VERSION
                        && compare_plugin_versions(&version, previous) == Ordering::Greater
                }))
        {
            selected = Some(version);
        }
    }
    selected
}

fn compare_plugin_versions(left: &str, right: &str) -> Ordering {
    match (Version::parse(left), Version::parse(right)) {
        (Ok(left), Ok(right)) => left.cmp(&right),
        (Ok(_), Err(_)) => Ordering::Greater,
        (Err(_), Ok(_)) => Ordering::Less,
        (Err(_), Err(_)) => left.cmp(right),
    }
}
