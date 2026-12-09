use crate::manifest::PluginManifest;
use crate::manifest::load_plugin_manifest;
use crate::manifest::parse_plugin_manifest;
use codex_file_system::resolve_symlink_write_paths;
use codex_file_system::write_bytes_atomically;
use codex_file_system::write_bytes_atomically_with_file_sync;
use codex_plugin::PluginId;
use codex_plugin::find_plugin_manifest_path;
use codex_plugin::validate_plugin_segment;
use codex_utils_absolute_path::AbsolutePathBuf;
use semver::Version;
use serde::Deserialize;
use serde::Serialize;
use serde_json::Value as JsonValue;
use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::io::Read;
use std::path::Path;
use std::path::PathBuf;
use tracing::warn;

pub const DEFAULT_PLUGIN_VERSION: &str = "local";
pub const PLUGINS_CACHE_DIR: &str = "plugins/cache";
pub const PLUGINS_DATA_DIR: &str = "plugins/data";
const REMOTE_PLUGIN_INSTALL_METADATA_FILE: &str = ".codex-remote-plugin-install.json";
const REMOTE_PLUGIN_INSTALL_METADATA_SCHEMA_VERSION: u8 = 1;
// Transactions stage beside the plugin root so activation stays a same-volume rename. The
// leading dot keeps them out of the plugin-name namespace, which never admits `.`.
const INSTALL_TRANSACTION_PREFIX: &str = ".plugin-install-";
const TRANSACTION_RECORD_PREFIX: &str = ".plugin-transaction-";
const INSTALL_OWNER_FILE: &str = ".codex-install-owner";
const MAX_TRANSACTION_RECORD_BYTES: u64 = 4_096;
const PLUGIN_INSTALL_METADATA_FILE: &str = ".codex-plugin-install.json";
const MAX_PLUGIN_INSTALL_METADATA_BYTES: usize = 65_536;
// A local source directory is the package, including dependencies and ordinary
// dotfiles. Budget traversal rather than guessing which names are disposable.
const MAX_LOCAL_PLUGIN_SOURCE_ENTRIES: usize = 100_000;
const MAX_LOCAL_PLUGIN_SOURCE_BYTES: u64 = 4 * 1024 * 1024 * 1024;
const MAX_LOCAL_PLUGIN_SOURCE_DEPTH: usize = 128;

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
        // not part of the effective publication observed by skills or MCP.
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
                || crate::marketplace_upgrade::recorded_git_marketplace_source_matches(
                    recorded, expected,
                )
        })
    }
}

const UNINSTALL_TRANSACTION_PREFIX: &str = ".plugin-uninstall-";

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

#[derive(Debug)]
pub(crate) struct PendingPluginInstall<G = ()> {
    // Keep publication authority through commit/rollback, but release it before
    // transaction-directory cleanup recursively removes the previous root.
    _publication_guard: G,
    result: PluginInstallResult,
    target_root: PathBuf,
    staged_root: PathBuf,
    backup_root: Option<PathBuf>,
    committed: bool,
    published: bool,
    publication_id: String,
    marketplace_source: Option<String>,
    plugin_source_revision: Option<String>,
    // Field drop follows the rollback Drop impl. Release entry ownership before
    // recursive cleanup, just like the publication guard.
    _entry_lock: fs::File,
    transaction_dir: Option<tempfile::TempDir>,
    recovery: TransactionRecovery,
}

impl<G> PendingPluginInstall<G> {
    pub(crate) fn result(&self) -> &PluginInstallResult {
        &self.result
    }

    pub(crate) fn bind_marketplace_source(&mut self, source: &str) -> Result<(), PluginStoreError> {
        self.marketplace_source = Some(source.to_string());
        self.persist_marketplace_provenance()
    }

    pub(crate) fn bind_marketplace_plugin_source_revision(
        &mut self,
        identity: &str,
    ) -> Result<(), PluginStoreError> {
        self.plugin_source_revision = Some(identity.to_string());
        self.persist_marketplace_provenance()
    }

    fn persist_marketplace_provenance(&mut self) -> Result<(), PluginStoreError> {
        let metadata = loop {
            let bytes = serde_json::to_vec(&PluginInstallMetadata {
                publication_id: self.publication_id.clone(),
                marketplace_source: self.marketplace_source.clone(),
                plugin_source_revision: self.plugin_source_revision.clone(),
            })
            .map_err(|err| PluginStoreError::Invalid(format!("failed to serialize plugin source identity: {err}")))?;
            if bytes.len() <= MAX_PLUGIN_INSTALL_METADATA_BYTES {
                break bytes;
            }
            // Acquisition proof is optional. Do not let it make an otherwise
            // readable transaction fail or commit an unreadable publication.
            if self.plugin_source_revision.take().is_none() {
                return Err(PluginStoreError::Invalid("plugin installation identity is too large".to_string()));
            }
        };
        write_bytes_atomically(&self.target_root.join(PLUGIN_INSTALL_METADATA_FILE), &metadata)
            .map_err(|err| PluginStoreError::io("failed to bind plugin marketplace source", err))
    }

    pub(crate) fn commit(self) -> Result<PluginInstallResult, PluginStoreError> {
        self.commit_or_restore(|| {})
    }

    pub(crate) fn publication_id(&self) -> &str {
        &self.publication_id
    }

    /// Record that the staged payload and its provenance are complete before
    /// the manager starts persisting user configuration.
    pub(crate) fn prepare_config_enable(&mut self, codex_home: &Path) -> Result<(), PluginStoreError> {
        let key = self.result.plugin_id.as_key();
        let (_, enabled) = config_plugin_state(codex_home, &self.target_root, &key)
            .map_err(|err| PluginStoreError::io("failed to inspect plugin config before enabling", err))?;
        // An already-enabled key proves nothing about this replacement. Keep
        // the original rollback phase until removing the publication marker.
        if !enabled {
            self.recovery.set_phase(TransactionPhase::Enabling(key))
                .map_err(|err| PluginStoreError::io("failed to record plugin config enable intent", err))?;
        }
        Ok(())
    }

    /// Commit like [`Self::commit`]. If the commit boundary fails, run
    /// `before_rollback` while publication and entry ownership are still held,
    /// so state written for this install is undone before its files roll back.
    pub(crate) fn commit_or_restore(
        mut self,
        before_rollback: impl FnOnce(),
    ) -> Result<PluginInstallResult, PluginStoreError> {
        // Removing the pending marker is the durable commit boundary. On failure,
        // retain rollback ownership instead of reporting an unreadable install as success.
        if let Err(err) = fs::remove_file(self.target_root.join(INSTALL_OWNER_FILE)) {
            // Keep recovery coupled to config until the restore attempt
            // finishes. If interrupted inside it, recovery must observe
            // whether config still needs the provisional publication.
            before_rollback();
            if let Err(error) = self.recovery.set_phase(TransactionPhase::Installing) {
                warn!("failed to record plugin install rollback intent: {error}");
            }
            return Err(PluginStoreError::io(
                "failed to commit plugin publication",
                err,
            ));
        }
        self.committed = true;
        self.recovery.release(&mut self.transaction_dir);
        Ok(self.result.clone())
    }

    fn rollback(&mut self) -> io::Result<()> {
        if self.published
            && fs::read_to_string(self.target_root.join(INSTALL_OWNER_FILE))?
                != self.publication_id
        {
            return Err(io::Error::other(
                "plugin publication was replaced; conflicting files retained",
            ));
        }
        if self.target_root.exists() && !self.published {
            return Err(io::Error::other(
                "unexpected plugin publication; conflicting files retained",
            ));
        }
        if self.published {
            fs::rename(&self.target_root, &self.staged_root)?;
        }
        if let Some(backup_root) = self.backup_root.as_ref()
            && backup_root.exists()
            && let Err(err) = fs::rename(backup_root, &self.target_root)
        {
            if self.staged_root.exists() {
                let _ = fs::rename(&self.staged_root, &self.target_root);
            }
            return Err(err);
        }
        Ok(())
    }
}

impl<G> Drop for PendingPluginInstall<G> {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        if let Err(err) = self.rollback() {
            let preserved_at = self.transaction_dir.take().map(tempfile::TempDir::keep);
            warn!(
                "failed to roll back plugin install at {}: {err}; transaction files preserved at {}",
                self.target_root.display(),
                preserved_at.as_deref().map_or_else(
                    || "<unknown>".to_string(),
                    |path| path.display().to_string()
                )
            );
        } else {
            self.recovery.release(&mut self.transaction_dir);
        }
    }
}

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

// One durable intent per locked cache entry; random sibling directories still
// own staging and retired bytes. The public owner marker is not a commit receipt.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum TransactionPhase {
    Installing,
    Enabling(String),
    Uninstalling,
    Clearing(String),
}

#[derive(Debug, Serialize, Deserialize)]
struct TransactionRecord {
    phase: TransactionPhase,
    directory: String,
    had_previous: bool,
}

#[derive(Debug)]
struct TransactionRecovery {
    path: PathBuf,
    record: TransactionRecord,
}

impl TransactionRecovery {
    fn begin(
        target: &Path,
        directory: &Path,
        phase: TransactionPhase,
        had_previous: bool,
    ) -> io::Result<Self> {
        let directory = directory.file_name().and_then(|name| name.to_str())
            .ok_or_else(|| io::Error::other("plugin transaction directory has no valid name"))?;
        let recovery = Self {
            path: transaction_record_path(target)?,
            record: TransactionRecord { phase, directory: directory.to_string(), had_previous },
        };
        recovery.persist()?;
        Ok(recovery)
    }

    fn set_phase(&mut self, phase: TransactionPhase) -> io::Result<()> {
        let previous = std::mem::replace(&mut self.record.phase, phase);
        if let Err(error) = self.persist() {
            self.record.phase = previous;
            return Err(error);
        }
        Ok(())
    }

    fn persist(&self) -> io::Result<()> {
        let bytes = serde_json::to_vec(&self.record).map_err(io::Error::other)?;
        if bytes.len() as u64 > MAX_TRANSACTION_RECORD_BYTES {
            return Err(io::Error::other("plugin transaction record exceeds its size limit"));
        }
        // Sync the record before any destructive rename. This recovery contract
        // concerns process death, not loss of unsynchronized directory entries.
        write_bytes_atomically_with_file_sync(&self.path, &bytes)
    }

    fn release(&self, directory: &mut Option<tempfile::TempDir>) {
        if let Err(err) = fs::remove_file(&self.path) {
            // Do not destroy the tree while the recovery record still names it.
            let _ = directory.take().map(tempfile::TempDir::keep);
            warn!(path = %self.path.display(), "failed to release plugin transaction record: {err}");
        }
    }
}

/// Resolve a transaction record's candidate cache entry even while its public
/// root is absent. Recovery still validates the record under the entry lock.
pub(crate) fn plugin_cache_entry_from_transaction_record(file_name: &str) -> Option<&str> {
    let name = file_name.strip_prefix(TRANSACTION_RECORD_PREFIX)?;
    validate_plugin_segment(name, "plugin name").ok()?;
    Some(name)
}

fn transaction_record_path(target: &Path) -> io::Result<PathBuf> {
    let name = target.file_name().ok_or_else(|| io::Error::other("plugin cache entry has no name"))?;
    let mut prefixed = std::ffi::OsString::from(TRANSACTION_RECORD_PREFIX);
    prefixed.push(name);
    Ok(target.with_file_name(prefixed))
}

fn plugin_path_exists(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err),
    }
}

fn is_ordinary_path(metadata: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if metadata.file_attributes() & 0x400 != 0 { // FILE_ATTRIBUTE_REPARSE_POINT
            return false;
        }
    }
    !metadata.is_symlink()
}

fn read_transaction_file(path: &Path, limit: u64) -> io::Result<Option<String>> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    if !metadata.is_file() || !is_ordinary_path(&metadata) {
        return Err(io::Error::other("unexpected plugin transaction file type"));
    }
    let mut contents = String::new();
    fs::File::open(path)?.take(limit + 1).read_to_string(&mut contents)?;
    if contents.len() as u64 > limit {
        return Err(io::Error::other("plugin transaction file exceeds its size limit"));
    }
    Ok(Some(contents))
}

fn config_plugin_state(codex_home: &Path, target: &Path, key: &str) -> io::Result<(bool, bool)> {
    let id = PluginId::parse(key).map_err(io::Error::other)?;
    let matches_component = |actual: Option<&std::ffi::OsStr>, expected: &str| {
        actual.and_then(std::ffi::OsStr::to_str).is_some_and(|actual| {
            actual == expected || (cfg!(windows) && actual.eq_ignore_ascii_case(expected))
        })
    };
    if !matches_component(target.file_name(), id.plugin_name())
        || !matches_component(target.parent().and_then(Path::file_name), id.marketplace_name())
    {
        return Err(io::Error::other("plugin transaction config key does not own this target"));
    }
    // Read the same user config target as the manager, not merged profile,
    // project, remote, or policy configuration. This is an observation only:
    // recovery must never re-enable or clear an independently edited key.
    let paths = resolve_symlink_write_paths(&codex_home.join(codex_config::CONFIG_TOML_FILE))?;
    let config = match fs::read_to_string(paths.write_path) {
        Ok(contents) => contents.parse::<toml::Table>().map_err(io::Error::other)?,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok((false, false)),
        Err(err) => return Err(err),
    };
    let Some(plugins) = config.get("plugins") else { return Ok((false, false)); };
    let plugins = plugins.as_table().ok_or_else(|| io::Error::other("invalid plugins table"))?;
    let Some(entry) = plugins.get(key) else { return Ok((false, false)); };
    let entry = entry.as_table().ok_or_else(|| io::Error::other("invalid plugin config entry"))?;
    Ok((true, entry.get("enabled").and_then(toml::Value::as_bool) == Some(true)))
}

// The caller holds exclusive cache-entry ownership for this entire operation.
pub(crate) fn recover_plugin_cache_entry(codex_home: &Path, target: &Path) -> io::Result<()> {
    let path = transaction_record_path(target)?;
    let Some(contents) = read_transaction_file(&path, MAX_TRANSACTION_RECORD_BYTES)? else {
        return Ok(());
    };
    let record: TransactionRecord = serde_json::from_str(&contents).map_err(io::Error::other)?;
    let prefix = match record.phase {
        TransactionPhase::Installing | TransactionPhase::Enabling(_) => INSTALL_TRANSACTION_PREFIX,
        TransactionPhase::Uninstalling | TransactionPhase::Clearing(_) => UNINSTALL_TRANSACTION_PREFIX,
    };
    if !record.directory.strip_prefix(prefix).is_some_and(|suffix| {
        !suffix.is_empty() && suffix.bytes().all(|byte| byte.is_ascii_alphanumeric())
    }) {
        return Err(io::Error::other("invalid plugin transaction directory identity"));
    }
    let directory = path.with_file_name(&record.directory);
    let directory_metadata = fs::symlink_metadata(&directory)?;
    if !directory_metadata.is_dir() || !is_ordinary_path(&directory_metadata) {
        return Err(io::Error::other("unexpected plugin transaction directory type"));
    }

    let target_exists = plugin_path_exists(target)?;
    match &record.phase {
        TransactionPhase::Installing | TransactionPhase::Enabling(_) => {
            recover_install(codex_home, target, &directory, &record, target_exists)?;
        }
        TransactionPhase::Uninstalling | TransactionPhase::Clearing(_) => {
            let backup = directory.join("removed-plugin-root");
            let backup_exists = plugin_path_exists(&backup)?;
            if target_exists == backup_exists {
                return Err(io::Error::other("conflicting plugin removal paths; preserving files"));
            }
            if backup_exists {
                let cleared = match &record.phase {
                    TransactionPhase::Clearing(key) => !config_plugin_state(codex_home, target, key)?.0,
                    _ => false,
                };
                if !cleared {
                    fs::rename(&backup, target)?;
                }
            }
        }
    }
    // Resolve publication before giving up the record. Recursive cleanup happens
    // after unlink so an interruption cannot replay a partially deleted backup.
    fs::remove_file(&path)?;
    if let Err(err) = fs::remove_dir_all(&directory) {
        warn!(path = %directory.display(), "failed to dispose of recovered plugin transaction: {err}");
    }
    Ok(())
}

fn recover_install(
    codex_home: &Path,
    target: &Path,
    directory: &Path,
    record: &TransactionRecord,
    mut target_exists: bool,
) -> io::Result<()> {
    let staged = directory.join("new-plugin-root");
    let backup = directory.join("previous-plugin-root");
    let mut staged_exists = plugin_path_exists(&staged)?;
    let backup_exists = plugin_path_exists(&backup)?;
    let target_is_regular_dir = target_exists && {
        let metadata = fs::symlink_metadata(target)?;
        metadata.is_dir() && is_ordinary_path(&metadata)
    };
    if target_is_regular_dir && !staged_exists {
        let marker = target.join(INSTALL_OWNER_FILE);
        let owner = read_transaction_file(&marker, MAX_TRANSACTION_RECORD_BYTES)?;
        let metadata = read_transaction_file(
            &target.join(PLUGIN_INSTALL_METADATA_FILE), MAX_PLUGIN_INSTALL_METADATA_BYTES as u64,
        )?;
        let our_publication = metadata.as_deref()
            .and_then(|raw| serde_json::from_str::<PluginInstallMetadata>(raw).ok())
            .is_some_and(|metadata| metadata.publication_id == record.directory);
        if our_publication && owner.is_none() {
            // The process already crossed the existing marker-removal boundary.
            return Ok(());
        }
        if our_publication && owner.as_deref() == Some(record.directory.as_str()) {
            if record.had_previous != backup_exists {
                return Err(io::Error::other("plugin replacement backup is not in its recorded state"));
            }
            if let TransactionPhase::Enabling(key) = &record.phase
                && config_plugin_state(codex_home, target, key)?.1
            {
                // The complete provisional payload is owned by this record
                // and the manager's configuration step took effect.
                return fs::remove_file(marker);
            }
            fs::rename(target, &staged)?;
            target_exists = false;
            staged_exists = true;
        }
    }
    match (target_exists, backup_exists, record.had_previous) {
        (false, true, true) => fs::rename(backup, target),
        (true, false, true) if staged_exists => Ok(()), // Before backup rename or after rollback.
        (false, false, false) if staged_exists => Ok(()),
        _ => Err(io::Error::other("conflicting plugin installation paths; preserving files")),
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

    fn legacy_plugin_data_root(&self, plugin_id: &PluginId) -> AbsolutePathBuf {
        self.data_root.join(format!(
            "{}-{}",
            plugin_id.plugin_name(),
            plugin_id.marketplace_name()
        ))
    }

    pub(crate) fn migrate_legacy_plugin_data_roots(&self, plugin_ids: &[PluginId]) {
        let modern_marketplaces: Vec<_> = plugin_ids.iter()
            .map(PluginId::marketplace_name)
            .collect();
        let mut plugin_ids_by_legacy_root = BTreeMap::<PathBuf, Vec<&PluginId>>::new();
        for plugin_id in plugin_ids {
            plugin_ids_by_legacy_root
                .entry(
                    self.legacy_plugin_data_root(plugin_id)
                        .as_path()
                        .to_path_buf(),
                )
                .or_default()
                .push(plugin_id);
        }

        for (legacy_root, plugin_ids) in plugin_ids_by_legacy_root {
            match fs::symlink_metadata(&legacy_root) {
                Ok(metadata) if metadata.is_dir() => {}
                Ok(_) => {
                    warn!(legacy_path = %legacy_root.display(), "leaving non-directory legacy data path unmigrated");
                    continue;
                }
                Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
                Err(err) => {
                    warn!(legacy_path = %legacy_root.display(), "failed to inspect legacy data path: {err}");
                    continue;
                }
            }
            let modern_marketplace = legacy_root.file_name().and_then(|name| name.to_str());
            if modern_marketplace.is_some_and(|name| {
                modern_marketplaces.iter().any(|marketplace| marketplace.eq_ignore_ascii_case(name))
                    || self.root.join(name).as_path().is_dir()
            }) {
                warn!(
                    legacy_path = %legacy_root.display(),
                    "legacy plugin data path overlaps a modern marketplace; leaving it unmigrated"
                );
                continue;
            }
            if plugin_ids.len() != 1 {
                let plugin_keys = plugin_ids
                    .iter()
                    .map(|plugin_id| plugin_id.as_key())
                    .collect::<Vec<_>>();
                warn!(
                    legacy_path = %legacy_root.display(),
                    plugins = ?plugin_keys,
                    "legacy plugin data directory is ambiguous; leaving it unmigrated"
                );
                continue;
            }

            // An unconfigured marketplace can still have data after removal.
            // Preserve any root shaped like a modern marketplace; only migrate
            // roots containing entries that cannot represent nested plugin data.
            if !is_unambiguous_legacy_data_root(&legacy_root).unwrap_or_else(|err| {
                warn!(legacy_path = %legacy_root.display(), "failed to inspect legacy plugin data: {err}");
                false
            }) {
                warn!(legacy_path = %legacy_root.display(), "legacy plugin data ownership is ambiguous; leaving it unmigrated");
                continue;
            }

            let plugin_id = plugin_ids[0];
            let destination = self.plugin_data_root(plugin_id);
            if destination.as_path().exists() {
                warn!(
                    plugin = plugin_id.as_key(),
                    legacy_path = %legacy_root.display(),
                    destination = %destination.as_path().display(),
                    "legacy and nested plugin data directories both exist; leaving the legacy directory unmigrated"
                );
                continue;
            }
            let Some(destination_parent) = destination.as_path().parent() else {
                warn!(
                    plugin = plugin_id.as_key(),
                    destination = %destination.as_path().display(),
                    "nested plugin data directory has no parent; leaving the legacy directory unmigrated"
                );
                continue;
            };
            if let Err(err) = fs::create_dir_all(destination_parent) {
                warn!(
                    plugin = plugin_id.as_key(),
                    destination = %destination.as_path().display(),
                    "failed to create nested plugin data parent; leaving the legacy directory unmigrated: {err}"
                );
                continue;
            }
            if let Err(err) = fs::rename(&legacy_root, destination.as_path()) {
                warn!(
                    plugin = plugin_id.as_key(),
                    legacy_path = %legacy_root.display(),
                    destination = %destination.as_path().display(),
                    "failed to migrate legacy plugin data directory: {err}"
                );
            }
        }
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

    pub fn is_installed(&self, plugin_id: &PluginId) -> bool {
        self.active_plugin_version(plugin_id).is_some()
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
        let _lease = self.lock_committed_plugin(&self.plugin_base_root(plugin_id)).ok()?;
        let version = self.active_version_under_entry_lock(plugin_id)?;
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
        self.begin_install_with_version_and_manifest(
            source_path,
            plugin_id,
            Some(plugin_version),
            InstallManifest::OnDisk,
            Some(extraction),
            before_publication,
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

    pub(crate) fn begin_uninstall(
        &self,
        plugin_id: &PluginId,
    ) -> Result<PendingPluginUninstall, PluginStoreError> {
        stage_plugin_uninstall(self, self.plugin_base_root(plugin_id).as_path())
    }

    /// Retire only the legacy cache names that cannot identify a modern entry.
    pub(crate) fn uninstall_legacy_remote_cache(
        &self,
        plugin_id: &PluginId,
        legacy_plugin_id: &str,
    ) -> Result<(), PluginStoreError> {
        // Legacy keys can contain '~', unlike any modern plugin name. Windows
        // 8.3 aliases may also contain '~'; preserve all ambiguous paths.
        if cfg!(windows)
            || !legacy_plugin_id.contains('~')
            || !legacy_plugin_id.bytes().all(|byte| {
                byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'~')
            })
        {
            return Ok(());
        }

        let path = self.root.join(plugin_id.marketplace_name()).join(legacy_plugin_id);
        stage_plugin_uninstall(self, path.as_path()).and_then(PendingPluginUninstall::commit)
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

#[expect(clippy::too_many_arguments, reason = "Staged validation binds the source and destination publication")]
fn replace_plugin_root_atomically<G>(
    source: &Path,
    extraction: Option<tempfile::TempDir>,
    store: &PluginStore,
    target_root: &Path,
    manifest: InstallManifest<'_>,
    plugin_id: PluginId,
    explicit_version: Option<String>,
    before_publication: impl FnOnce() -> Result<G, PluginStoreError>,
) -> Result<PendingPluginInstall<G>, PluginStoreError> {
    let Some(parent) = target_root.parent() else {
        return Err(PluginStoreError::Invalid(format!(
            "plugin cache path has no parent: {}",
            target_root.display()
        )));
    };

    fs::create_dir_all(parent)
        .map_err(|err| PluginStoreError::io("failed to create plugin cache directory", err))?;
    let staged_dir = tempfile::Builder::new()
        .prefix(INSTALL_TRANSACTION_PREFIX)
        .tempdir_in(parent)
        .map_err(|err| {
            PluginStoreError::io("failed to create temporary plugin cache directory", err)
        })?;
    let canonical_source = fs::canonicalize(source)
        .map_err(|err| PluginStoreError::io("failed to resolve plugin source", err))?;
    let canonical_target = fs::canonicalize(parent)
        .map_err(|err| PluginStoreError::io("failed to resolve plugin cache parent", err))?
        .join(plugin_id.plugin_name());
    // A source inside our own destination still needs exclusive authority
    // during staging: another publisher could otherwise remove it mid-copy.
    let lock_target = || {
        let lock = try_lock_plugin_cache_entry(target_root)
            .map_err(|err| PluginStoreError::io("plugin cache entry is busy or unavailable", err))?;
        store.recover_under_entry_lock(target_root)
            .map_err(|err| PluginStoreError::io("failed to recover plugin transaction", err))?;
        Ok::<_, PluginStoreError>(lock)
    };
    let self_install = canonical_source.starts_with(&canonical_target)
        || source.starts_with(target_root)
        || fs::canonicalize(target_root)
            .is_ok_and(|target| canonical_source.starts_with(target));
    let same_entry_lock = if self_install {
        Some(lock_target()?)
    } else {
        None
    };
    let source_lease = if !self_install && extraction.is_none() {
        cache_entry_containing_source(store, &canonical_source)?
            .map(|entry| store.lock_committed_plugin(&entry))
            .transpose()?
    } else {
        None
    };
    let canonical_staging = fs::canonicalize(staged_dir.path())
        .map_err(|err| PluginStoreError::io("failed to resolve plugin staging directory", err))?;
    if canonical_staging.starts_with(&canonical_source) {
        return Err(PluginStoreError::Invalid(
            "plugin source contains its installation staging directory".to_string(),
        ));
    }
    // Validate the exact tree used for copying, while a cached source is leased.
    let manifest = resolve_install_manifest(&canonical_source, manifest);
    let expected_manifest = plugin_manifest_for_source_at(source, &canonical_source, manifest)?;
    if expected_manifest.name != plugin_id.plugin_name() {
        return Err(PluginStoreError::Invalid(format!(
            "plugin.json name `{}` does not match marketplace plugin name `{}`",
            expected_manifest.name,
            plugin_id.plugin_name()
        )));
    }
    let inferred_version = explicit_version.is_none();
    let plugin_version = match explicit_version {
        Some(version) => version,
        None => plugin_version_for_install_manifest(&canonical_source, manifest)?,
    };
    validate_plugin_version_segment(&plugin_version).map_err(PluginStoreError::Invalid)?;
    let result = PluginInstallResult {
        installed_path: store.plugin_root(&plugin_id, &plugin_version),
        plugin_id,
        plugin_version,
    };
    let staged_root = staged_dir.path().join("new-plugin-root");
    let staged_version_root = staged_root.join(&result.plugin_version);
    if let Some(extraction) = extraction {
        let extraction_root = fs::canonicalize(extraction.path()).map_err(|err| {
            PluginStoreError::io("failed to resolve plugin extraction directory", err)
        })?;
        if canonical_source == extraction_root || !canonical_source.starts_with(&extraction_root) {
            return Err(PluginStoreError::Invalid(
                "plugin bundle source is not inside its owned extraction directory".to_string(),
            ));
        }
        fs::create_dir(&staged_root)
            .map_err(|err| PluginStoreError::io("failed to create plugin target directory", err))?;
        match fs::rename(&canonical_source, &staged_version_root) {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::CrossesDevices => {
                // Archive extraction already applied its own entry/payload limits.
                copy_dir_recursive(&canonical_source, &staged_version_root, None, 0)?;
            }
            Err(err) => {
                return Err(PluginStoreError::io("failed to stage extracted plugin tree", err));
            }
        }
    } else {
        let mut budget = CopyBudget::default();
        copy_dir_recursive(&canonical_source, &staged_version_root, Some(&mut budget), 0)?;
    }
    drop(source_lease);
    if let InstallManifest::Fallback(contents) = manifest
        && find_plugin_manifest_path(&staged_version_root).is_none()
    {
        // Only fill a missing manifest in the private copy. If a real manifest
        // appeared during the copy, validate it instead of overwriting it.
        let manifest_path = staged_version_root.join(".codex-plugin/plugin.json");
        let Some(manifest_parent) = manifest_path.parent() else {
            return Err(PluginStoreError::Invalid(
                "plugin manifest path has no parent".to_string(),
            ));
        };
        fs::create_dir_all(manifest_parent).map_err(|err| {
            PluginStoreError::io("failed to create plugin manifest directory", err)
        })?;
        fs::write(&manifest_path, contents)
            .map_err(|err| PluginStoreError::io("failed to write fallback plugin manifest", err))?;
    }

    validate_staged_manifest(source, &staged_version_root, &result, inferred_version)?;

    let Some(publication_id) = staged_dir.path().file_name() else {
        return Err(PluginStoreError::Invalid(
            "plugin staging directory has no name".to_string(),
        ));
    };
    let publication_id = publication_id.to_string_lossy().into_owned();
    fs::write(staged_root.join(INSTALL_OWNER_FILE), &publication_id)
        .map_err(|err| PluginStoreError::io("failed to identify staged plugin publication", err))?;
    let metadata = serde_json::to_vec(&PluginInstallMetadata {
        publication_id: publication_id.clone(),
        marketplace_source: None,
        plugin_source_revision: None,
    }).map_err(|err| PluginStoreError::Invalid(format!("failed to serialize plugin installation identity: {err}")))?;
    fs::write(staged_root.join(PLUGIN_INSTALL_METADATA_FILE), metadata)
        .map_err(|err| PluginStoreError::io("failed to write plugin installation identity", err))?;
    // Independent staging finishes before destination readers are excluded.
    let entry_lock = match same_entry_lock {
        Some(lock) => lock,
        None => lock_target()?,
    };
    // Downloads, extraction and source copying do not hold snapshot authority.
    // Revalidate only after staging, under the per-entry publication lock.
    let publication_guard = before_publication()?;
    let had_previous = plugin_path_exists(target_root)
        .map_err(|err| PluginStoreError::io("failed to inspect plugin cache entry", err))?;
    let backup_root = had_previous.then(|| staged_dir.path().join("previous-plugin-root"));
    let recovery = TransactionRecovery::begin(
        target_root, staged_dir.path(), TransactionPhase::Installing, had_previous,
    ).map_err(|err| PluginStoreError::io("failed to record plugin install intent", err))?;
    if let Some(backup_root) = backup_root.as_ref()
        && let Err(err) = fs::rename(target_root, backup_root)
    {
        recovery.release(&mut Some(staged_dir));
        return Err(PluginStoreError::io("failed to back up plugin cache entry", err));
    }

    let mut transaction = PendingPluginInstall {
        _publication_guard: publication_guard,
        result,
        target_root: target_root.to_path_buf(),
        staged_root,
        backup_root,
        committed: false,
        published: false,
        publication_id,
        marketplace_source: None,
        plugin_source_revision: None,
        _entry_lock: entry_lock,
        transaction_dir: Some(staged_dir),
        recovery,
    };
    if let Err(err) = fs::rename(&transaction.staged_root, target_root) {
        return Err(PluginStoreError::io(
            "failed to activate updated plugin cache entry",
            err,
        ));
    }
    transaction.published = true;
    Ok(transaction)
}

fn validate_staged_manifest(
    source: &Path,
    staged_root: &Path,
    result: &PluginInstallResult,
    inferred_version: bool,
) -> Result<(), PluginStoreError> {
    #[derive(Deserialize)]
    struct RawName {
        #[serde(default)]
        name: String,
    }

    let path = find_plugin_manifest_path(staged_root)
        .ok_or_else(|| PluginStoreError::Invalid("staged plugin.json is missing".to_string()))?;
    let mut contents = crate::manifest::read_manifest_text(&path)
        .map_err(|err| PluginStoreError::io("failed to read staged plugin.json", err))?;
    let raw_name: RawName = serde_json::from_str(&contents)
        .map_err(|err| PluginStoreError::Invalid(format!("failed to parse staged plugin.json: {err}")))?;
    let normalize_name = raw_name.name.trim().is_empty();
    if inferred_version
        && plugin_manifest_version_from_text(&contents)?.as_deref()
            .unwrap_or(DEFAULT_PLUGIN_VERSION) != result.plugin_version
    {
        return Err(PluginStoreError::Invalid(
            "staged plugin version differs from the selected source".to_string(),
        ));
    }
    if normalize_name {
        // Resolve against the original source basename, enforcing full
        // manifest validation before a JSON map could collapse duplicate keys.
        let original = parse_plugin_manifest(source, &path, &contents)
            .map_err(|err| PluginStoreError::Invalid(format!("failed to validate staged plugin.json: {err}")))?;
        let mut value: JsonValue = serde_json::from_str(&contents)
            .map_err(|err| PluginStoreError::Invalid(format!("failed to parse staged plugin.json: {err}")))?;
        let object = value.as_object_mut().ok_or_else(|| {
            PluginStoreError::Invalid("staged plugin.json must be an object".to_string())
        })?;
        object.insert("name".to_string(), JsonValue::String(original.name));
        contents = serde_json::to_string(&value).map_err(|err| {
            PluginStoreError::Invalid(format!("failed to normalize staged plugin name: {err}"))
        })?;
        if contents.len() > crate::manifest::MAX_MANIFEST_BYTES {
            return Err(PluginStoreError::Invalid("staged plugin manifest exceeds size limit".to_string()));
        }
    }
    let finalized = parse_plugin_manifest(staged_root, &path, &contents)
        .map_err(|err| PluginStoreError::Invalid(format!("failed to validate staged plugin.json: {err}")))?;
    if finalized.name != result.plugin_id.plugin_name() {
        return Err(PluginStoreError::Invalid(
            "staged plugin name differs from the selected source".to_string(),
        ));
    }
    if normalize_name {
        write_bytes_atomically(&path, contents.as_bytes())
            .map_err(|err| PluginStoreError::io("failed to persist staged plugin name", err))?;
    }
    Ok(())
}

fn cache_entry_containing_source(
    store: &PluginStore,
    canonical_source: &Path,
) -> Result<Option<AbsolutePathBuf>, PluginStoreError> {
    let canonical_cache = fs::canonicalize(store.root().as_path())
        .map_err(|err| PluginStoreError::io("failed to resolve plugin cache root", err))?;
    let Ok(relative) = canonical_source.strip_prefix(&canonical_cache) else {
        return Ok(None);
    };
    let mut components = relative.components();
    let (Some(marketplace), Some(plugin)) = (components.next(), components.next()) else {
        return Ok(None);
    };
    if plugin.as_os_str().to_string_lossy().starts_with('.') {
        return Ok(None);
    }
    AbsolutePathBuf::try_from(canonical_cache.join(marketplace).join(plugin))
        .map(Some)
        .map_err(|err| PluginStoreError::Invalid(format!("invalid cached plugin source: {err}")))
}

fn is_unambiguous_legacy_data_root(path: &Path) -> io::Result<bool> {
    let mut has_legacy_entry = false;
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        if file_type.is_symlink()
            || (file_type.is_dir()
                && entry.file_name().to_str().is_none_or(|name| {
                    validate_plugin_segment(name, "plugin name").is_ok()
                }))
        {
            return Ok(false);
        }
        has_legacy_entry = true;
    }
    Ok(has_legacy_entry)
}

fn stage_plugin_uninstall(store: &PluginStore, path: &Path) -> Result<PendingPluginUninstall, PluginStoreError> {
    let entry_lock = try_lock_plugin_cache_entry(path)
        .map_err(|err| PluginStoreError::io("plugin cache entry is busy or unavailable", err))?;
    store.recover_under_entry_lock(path)
        .map_err(|err| PluginStoreError::io("failed to recover plugin transaction", err))?;
    match fs::symlink_metadata(path) {
        Ok(_) => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return Ok(PendingPluginUninstall {
                target_root: path.to_path_buf(),
                backup_root: None,
                transaction_dir: None,
                committed: false,
                _entry_lock: entry_lock,
                recovery: None,
            });
        }
        Err(err) => {
            return Err(PluginStoreError::io(
                "failed to inspect plugin cache entry before removal",
                err,
            ));
        }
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

#[derive(Default)]
struct CopyBudget {
    entries: usize,
    bytes: u64,
}

fn local_copy_budget_exceeded(dimension: &str, limit: impl std::fmt::Display) -> PluginStoreError {
    PluginStoreError::Invalid(format!("local plugin source exceeds {dimension} limit of {limit}"))
}

fn copy_dir_recursive(
    source: &Path,
    target: &Path,
    mut budget: Option<&mut CopyBudget>,
    depth: usize,
) -> Result<(), PluginStoreError> {
    if budget.is_some() && depth > MAX_LOCAL_PLUGIN_SOURCE_DEPTH {
        return Err(local_copy_budget_exceeded(
            "depth",
            MAX_LOCAL_PLUGIN_SOURCE_DEPTH,
        ));
    }
    fs::create_dir_all(target)
        .map_err(|err| PluginStoreError::io("failed to create plugin target directory", err))?;

    for entry in fs::read_dir(source)
        .map_err(|err| PluginStoreError::io("failed to read plugin source directory", err))?
    {
        let entry =
            entry.map_err(|err| PluginStoreError::io("failed to enumerate plugin source", err))?;
        if let Some(budget) = budget.as_deref_mut() {
            if budget.entries == MAX_LOCAL_PLUGIN_SOURCE_ENTRIES {
                return Err(local_copy_budget_exceeded(
                    "entry count",
                    MAX_LOCAL_PLUGIN_SOURCE_ENTRIES,
                ));
            }
            budget.entries += 1;
        }
        let source_path = entry.path();
        let target_path = target.join(entry.file_name());
        let file_type = entry
            .file_type()
            .map_err(|err| PluginStoreError::io("failed to inspect plugin source entry", err))?;

        if file_type.is_dir() {
            copy_dir_recursive(&source_path, &target_path, budget.as_deref_mut(), depth + 1)?;
        } else if file_type.is_file() {
            if let Some(budget) = budget.as_deref_mut() {
                let size = entry
                    .metadata()
                    .map_err(|err| PluginStoreError::io("failed to inspect plugin source file", err))?
                    .len();
                if size > MAX_LOCAL_PLUGIN_SOURCE_BYTES - budget.bytes {
                    return Err(local_copy_budget_exceeded(
                        "total file bytes",
                        MAX_LOCAL_PLUGIN_SOURCE_BYTES,
                    ));
                }
            }
            // Preserve filesystem copy semantics (including permissions and
            // filesystem acceleration). Check actual bytes as well as the
            // preflight size in case an independently edited source grew.
            let copied = fs::copy(&source_path, &target_path)
                .map_err(|err| PluginStoreError::io("failed to copy plugin file", err))?;
            if let Some(budget) = budget.as_deref_mut() {
                if copied > MAX_LOCAL_PLUGIN_SOURCE_BYTES - budget.bytes {
                    return Err(local_copy_budget_exceeded(
                        "total file bytes",
                        MAX_LOCAL_PLUGIN_SOURCE_BYTES,
                    ));
                }
                budget.bytes += copied;
            }
        } else {
            return Err(PluginStoreError::Invalid(format!(
                "unsupported plugin source entry type: {}",
                source_path.display()
            )));
        }
    }

    Ok(())
}
