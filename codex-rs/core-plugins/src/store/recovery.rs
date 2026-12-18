use super::INSTALL_OWNER_FILE;
use super::MAX_PLUGIN_INSTALL_METADATA_BYTES;
use super::PLUGIN_INSTALL_METADATA_FILE;
use super::PluginInstallMetadata;
use codex_file_system::resolve_symlink_write_paths;
use codex_file_system::write_bytes_atomically_with_file_sync;
use codex_plugin::PluginId;
use codex_plugin::validate_plugin_segment;
use serde::Deserialize;
use serde::Serialize;
use std::fs;
use std::io::Read;
use std::io;
use std::path::Path;
use std::path::PathBuf;
use tracing::warn;

// Transactions stage beside the plugin root so activation stays a same-volume rename. The
// leading dot keeps them out of the plugin-name namespace, which never admits `.`.
pub(super) const INSTALL_TRANSACTION_PREFIX: &str = ".plugin-install-";
const TRANSACTION_RECORD_PREFIX: &str = ".plugin-transaction-";

const MAX_TRANSACTION_RECORD_BYTES: u64 = 4_096;

pub(super) const UNINSTALL_TRANSACTION_PREFIX: &str = ".plugin-uninstall-";

// One durable intent per locked cache entry; random sibling directories still
// own staging and retired bytes. The public owner marker is not a commit receipt.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum TransactionPhase {
    Installing,
    Enabling(String),
    Uninstalling,
    Clearing(String),
}

#[derive(Debug, Serialize, Deserialize)]
pub(super) struct TransactionRecord {
    pub(super) phase: TransactionPhase,
    directory: String,
    had_previous: bool,
}

#[derive(Debug)]
pub(super) struct TransactionRecovery {
    pub(super) path: PathBuf,
    pub(super) record: TransactionRecord,
}

impl TransactionRecovery {
    pub(super) fn begin(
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

    pub(super) fn set_phase(&mut self, phase: TransactionPhase) -> io::Result<()> {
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

    pub(super) fn release(&self, directory: &mut Option<tempfile::TempDir>) {
        if let Err(err) = fs::remove_file(&self.path) {
            // Do not destroy the tree while the recovery record still names it.
            let _ = directory.take().map(tempfile::TempDir::keep);
            warn!(
                target: "codex_core_plugins::store",
                path = %self.path.display(), "failed to release plugin transaction record: {err}"
            );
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

pub(super) fn transaction_record_path(target: &Path) -> io::Result<PathBuf> {
    let name = target.file_name().ok_or_else(|| io::Error::other("plugin cache entry has no name"))?;
    let mut prefixed = std::ffi::OsString::from(TRANSACTION_RECORD_PREFIX);
    prefixed.push(name);
    Ok(target.with_file_name(prefixed))
}

pub(super) fn plugin_path_exists(path: &Path) -> io::Result<bool> {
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

pub(super) fn config_plugin_state(codex_home: &Path, target: &Path, key: &str) -> io::Result<(bool, bool)> {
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
        warn!(
            target: "codex_core_plugins::store",
            path = %directory.display(), "failed to dispose of recovered plugin transaction: {err}"
        );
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
