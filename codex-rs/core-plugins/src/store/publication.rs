use super::DEFAULT_PLUGIN_VERSION;
use super::INSTALL_OWNER_FILE;
use super::InstallManifest;
use super::MAX_PLUGIN_INSTALL_METADATA_BYTES;
use super::PLUGIN_INSTALL_METADATA_FILE;
use super::PluginInstallMetadata;
use super::PluginInstallResult;
use super::PluginStore;
use super::PluginStoreError;
use super::RetiredPluginRoot;
use super::plugin_manifest_for_source_at;
use super::plugin_manifest_version_from_text;
use super::plugin_version_for_install_manifest;
use super::recovery::INSTALL_TRANSACTION_PREFIX;
use super::recovery::TransactionPhase;
use super::recovery::TransactionRecovery;
use super::recovery::UNINSTALL_TRANSACTION_PREFIX;
use super::recovery::config_plugin_state;
use super::recovery::plugin_path_exists;
use super::resolve_install_manifest;
use super::try_lock_plugin_cache_entry;
use super::validate_plugin_version_segment;
use crate::manifest::parse_plugin_manifest;
use codex_file_system::write_bytes_atomically;
use codex_plugin::PluginId;
use codex_plugin::find_plugin_manifest_path;
use codex_utils_absolute_path::AbsolutePathBuf;
use serde::Deserialize;
use serde_json::Value as JsonValue;
use std::fs;
use std::io;
use std::path::Path;
use std::path::PathBuf;
use tracing::warn;

// A local source directory is the package, including dependencies and ordinary
// dotfiles. Budget traversal rather than guessing which names are disposable.
pub(crate) const MAX_LOCAL_PLUGIN_SOURCE_ENTRIES: usize = 100_000;
pub(crate) const MAX_LOCAL_PLUGIN_SOURCE_BYTES: u64 = 4 * 1024 * 1024 * 1024;
pub(crate) const MAX_LOCAL_PLUGIN_SOURCE_DEPTH: usize = 128;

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
                warn!(
                    target: "codex_core_plugins::store",
                    "failed to record plugin install rollback intent: {error}"
                );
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
                target: "codex_core_plugins::store",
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

#[expect(clippy::too_many_arguments, reason = "Staged validation binds the source and destination publication")]
pub(super) fn replace_plugin_root_atomically<G>(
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

pub(super) fn stage_plugin_uninstall(store: &PluginStore, path: &Path, remote_id: Option<&str>) -> Result<PendingPluginUninstall, PluginStoreError> {
    let entry_lock = try_lock_plugin_cache_entry(path)
        .map_err(|err| PluginStoreError::io("plugin cache entry is busy or unavailable", err))?;
    store.recover_under_entry_lock(path)
        .map_err(|err| PluginStoreError::io("failed to recover plugin transaction", err))?;
    // Remote and local installations share a Windows cache namespace. Check
    // the recovered publication under the same lock that owns the rename.
    let present = plugin_path_exists(path)
        .map_err(|err| PluginStoreError::io("failed to inspect plugin cache entry before removal", err))?;
    if !present || (remote_id.is_some() && super::read_remote_plugin_install_metadata_at(
        &path.join(super::REMOTE_PLUGIN_INSTALL_METADATA_FILE),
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
