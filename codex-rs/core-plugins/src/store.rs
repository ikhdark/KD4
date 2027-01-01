//! The plugin store: its layout, entry locks, and starting an install or removal.

use codex_plugin::PluginId;
use codex_utils_absolute_path::AbsolutePathBuf;
use std::fs;
use std::io;
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;
use std::time::Instant;

mod installation_record;
mod plugin_version;
mod publication;
mod recovery;
mod remote_identity;
mod source_copy;
mod source_manifest;
mod uninstall;

pub(crate) use crate::store::source_copy::MAX_LOCAL_PLUGIN_SOURCE_BYTES;
pub(crate) use crate::store::source_copy::MAX_LOCAL_PLUGIN_SOURCE_DEPTH;
pub(crate) use crate::store::source_copy::MAX_LOCAL_PLUGIN_SOURCE_ENTRIES;
pub(crate) use publication::PendingPluginInstall;
pub(crate) use crate::store::uninstall::PendingPluginUninstall;
use publication::replace_plugin_root_atomically;
use crate::store::uninstall::stage_plugin_uninstall;
pub(crate) use recovery::plugin_cache_entry_from_transaction_record;
use recovery::plugin_path_exists;
pub(crate) use recovery::recover_plugin_cache_entry;
use recovery::transaction_record_path;
pub use plugin_version::DEFAULT_PLUGIN_VERSION;
pub use plugin_version::validate_plugin_version_segment;
pub use source_manifest::plugin_version_for_source;
pub(crate) use installation_record::PluginReadLease;
pub(crate) use remote_identity::is_remote_publication;
pub(crate) use source_manifest::plugin_version_for_source_with_fallback_manifest;
use installation_record::PluginInstallMetadata;
use plugin_version::active_plugin_version_in;
use remote_identity::read_remote_plugin_install_metadata_at;
use source_manifest::InstallManifest;
use source_manifest::plugin_manifest_for_source_at;
use source_manifest::plugin_manifest_version_from_text;
use source_manifest::plugin_version_for_install_manifest;
use source_manifest::resolve_install_manifest;

pub const PLUGINS_CACHE_DIR: &str = "plugins/cache";
pub const PLUGINS_DATA_DIR: &str = "plugins/data";
const REMOTE_PLUGIN_INSTALL_METADATA_FILE: &str = ".codex-remote-plugin-install.json";
const INSTALL_OWNER_FILE: &str = ".codex-install-owner";
const PLUGIN_INSTALL_METADATA_FILE: &str = ".codex-plugin-install.json";
const MAX_PLUGIN_INSTALL_METADATA_BYTES: usize = 65_536;

const CACHE_ROOT_UNRESOLVED: &str = "failed to resolve plugin cache root";
const ENTRY_UNAVAILABLE: &str = "plugin cache entry is busy or unavailable";
const ENTRY_NOT_INSPECTED: &str = "failed to inspect plugin cache entry";
const ENTRY_WITHOUT_NAME: &str = "plugin cache entry has no name";
const TRANSACTION_NOT_RECOVERED: &str = "failed to recover plugin transaction";
const PUBLICATION_STATE_NOT_INSPECTED: &str = "failed to inspect plugin publication state";

/// Whether an entry beside plugin cache roots is reserved store state (a live transaction, or
/// one preserved after a failed rollback) rather than a plugin cache root.
pub(crate) fn is_reserved_plugin_cache_entry(file_name: &str) -> bool {
    file_name.starts_with('.')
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

impl PluginStore {
    pub fn new(codex_home: PathBuf) -> Self {
        Self::try_new(codex_home)
            .unwrap_or_else(|err| panic!("plugin cache root should be absolute: {err}"))
    }

    pub fn try_new(codex_home: PathBuf) -> Result<Self, PluginStoreError> {
        let root = AbsolutePathBuf::from_absolute_path_checked(codex_home.join(PLUGINS_CACHE_DIR))
            .map_err(|err| PluginStoreError::io(CACHE_ROOT_UNRESOLVED, err))?;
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
        let busy = |err| PluginStoreError::io(ENTRY_UNAVAILABLE, err);
        let entry_lock = read_plugin_cache_entry(base.as_path()).map_err(busy)?;
        let record = transaction_record_path(base.as_path())
            .map_err(|err| PluginStoreError::io("failed to locate plugin transaction", err))?;
        let entry_lock = if plugin_path_exists(&record)
            .map_err(|err| PluginStoreError::io("failed to inspect plugin transaction", err))?
        {
            // Lock upgrades are not atomic. Reread the record under exclusive
            // ownership, and retain that lease for this first recovered read.
            drop(entry_lock);
            let exclusive = lock_plugin_cache_entry(base.as_path()).map_err(busy)?;
            self.recover_under_entry_lock(base.as_path())
                .map_err(|err| PluginStoreError::io(TRANSACTION_NOT_RECOVERED, err))?;
            exclusive
        } else {
            entry_lock
        };
        if base.join(INSTALL_OWNER_FILE).as_path().try_exists()
            .map_err(|err| PluginStoreError::io(PUBLICATION_STATE_NOT_INSPECTED, err))? {
            return Err(PluginStoreError::Uncommitted);
        }
        Ok(entry_lock)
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
                    .map_err(|err| PluginStoreError::io(ENTRY_NOT_INSPECTED, err))?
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

}

#[derive(Debug, thiserror::Error)]
pub enum PluginStoreError {
    #[error("{context}: {source}")]
    Io {
        context: &'static str,
        #[source]
        source: io::Error,
    },

    /// An install was interrupted and left no record to recover from. The refresh of
    /// installed plugins replaces such an entry; until then it is not installed.
    #[error("plugin installation is not complete")]
    Uncommitted,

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
            Self::Uncommitted | Self::Invalid(_) => None,
        }
    }
}

pub(crate) fn error_context_sub_error_type(context: &str) -> String {
    context.to_ascii_lowercase().replace(' ', "_")
}

const ENTRY_OWNER_WAIT: Duration = Duration::from_secs(10);
const ENTRY_READER_WAIT: Duration = Duration::from_secs(2);
const ENTRY_LOCK_POLL_INTERVAL: Duration = Duration::from_millis(20);

/// Stable per-entry ownership. Never unlink the lock file: another process may
/// still have its inode open. Other owners hold it only for a short copy or swap.
/// The wait is bounded, and the config lock is always taken after this one.
pub(crate) fn lock_plugin_cache_entry(target_root: &Path) -> io::Result<fs::File> {
    let file = open_plugin_cache_entry_lock(target_root)?;
    wait_for_entry_lock(ENTRY_OWNER_WAIT, || file.try_lock())?;
    Ok(file)
}

/// For background work that skips a busy entry instead of waiting for it.
pub(crate) fn try_lock_plugin_cache_entry(target_root: &Path) -> io::Result<fs::File> {
    let file = open_plugin_cache_entry_lock(target_root)?;
    file.try_lock().map_err(io::Error::from)?;
    Ok(file)
}

fn read_plugin_cache_entry(target_root: &Path) -> io::Result<fs::File> {
    let file = open_plugin_cache_entry_lock(target_root)?;
    wait_for_entry_lock(ENTRY_READER_WAIT, || file.try_lock_shared())?;
    Ok(file)
}

fn wait_for_entry_lock(
    limit: Duration,
    try_lock: impl Fn() -> Result<(), fs::TryLockError>,
) -> io::Result<()> {
    let deadline = Instant::now() + limit;
    loop {
        match try_lock() {
            Err(fs::TryLockError::WouldBlock) if Instant::now() < deadline => {
                std::thread::sleep(ENTRY_LOCK_POLL_INTERVAL);
            }
            result => return result.map_err(io::Error::from),
        }
    }
}

fn open_plugin_cache_entry_lock(target_root: &Path) -> io::Result<fs::File> {
    let parent = target_root
        .parent()
        .ok_or_else(|| io::Error::other("plugin cache entry has no parent"))?;
    fs::create_dir_all(parent)?;
    let parent = fs::canonicalize(parent)?;
    let name = target_root
        .file_name()
        .ok_or_else(|| io::Error::other(ENTRY_WITHOUT_NAME))?;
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

fn cache_path_without_parent(path: &Path) -> PluginStoreError {
    PluginStoreError::Invalid(format!("plugin cache path has no parent: {}", path.display()))
}
