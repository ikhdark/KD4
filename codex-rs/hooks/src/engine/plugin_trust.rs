//! Verifies plugin contents at execution, including one-time legacy approval migration.
//!
//! Runtime discovery declares approvals without scanning bundles. Windows binds
//! execution to a sealed version, coalescing preparation per root and approved
//! digest. Legacy approvals keep their existing first-use migration boundary.
//! Ported from upstream 2bf2bdf82c ("Bind plugin hook approval to plugin contents").

use std::fs;
use std::io;
use std::io::Write;
use std::sync::Arc;
use std::sync::Mutex;

use codex_config::ConfigLayerSource;
use codex_config::ConfigLayerStack;
use codex_config::ConfigLayerStackOrdering;
use codex_utils_absolute_path::AbsolutePathBuf;
use sha2::Digest;
use sha2::Sha256;

#[cfg(windows)]
#[derive(Debug, Default)]
pub(super) struct PluginVersionCache {
    versions: Arc<tokio::sync::Mutex<std::collections::HashMap<String, Arc<super::plugin_snapshot::PluginSnapshot>>>>,
}

#[derive(Debug, Clone)]
pub(crate) struct PluginHookTrust {
    pub(super) root: AbsolutePathBuf,
    pub(super) declaration_hash: String,
    pub(super) trusted_hash: String,
    pub(super) trusted_content_hash: Option<String>,
    pub(super) legacy_baseline: Option<Arc<LegacyTrustBaseline>>,
    #[cfg(windows)]
    pub(super) version_cache: Arc<PluginVersionCache>,
}

impl PartialEq for PluginHookTrust {
    fn eq(&self, other: &Self) -> bool {
        self.root == other.root
            && self.declaration_hash == other.declaration_hash
            && self.trusted_hash == other.trusted_hash
            && self.trusted_content_hash == other.trusted_content_hash
            && self.legacy_baseline == other.legacy_baseline
    }
}

impl Eq for PluginHookTrust {}

impl PluginHookTrust {
    #[cfg(windows)]
    pub(super) async fn verified_version(
        &self,
    ) -> io::Result<Arc<super::plugin_snapshot::PluginSnapshot>> {
        if self.trusted_hash != self.declaration_hash {
            return Err(io::Error::other("plugin hook declaration changed; approval required"));
        }
        let trust = self.clone();
        let mut versions = Arc::clone(&self.version_cache.versions).lock_owned().await;
        let (cancelled, _cancel_on_drop) = tokio::sync::oneshot::channel::<()>();
        tokio::task::spawn_blocking(move || {
            let cancelled = || cancelled.is_closed();
            ensure_active(&cancelled)?;
            let expected = match (&trust.trusted_content_hash, &trust.legacy_baseline) {
                (Some(hash), _) => Some(hash.clone()),
                (None, Some(baseline)) => baseline.read()?,
                (None, None) => None,
            };
            // The key names the approved sealed content, not the mutable
            // installation. A new approval cannot reuse a previous digest.
            if let Some(hash) = &expected
                && let Some(snapshot) = versions.get(hash)
            {
                if !trust.matches_for_execution(hash, &cancelled)? {
                    return Err(io::Error::other("plugin approval no longer matches this version"));
                }
                ensure_active(&cancelled)?;
                return Ok(Arc::clone(snapshot));
            }

            let (snapshot, hash) = super::plugin_snapshot::PluginSnapshot::stage(&trust.root, &cancelled)?;
            ensure_active(&cancelled)?;
            if !trust.matches_for_execution(&hash, &cancelled)? {
                return Err(io::Error::other("plugin contents changed; hook approval required"));
            }
            ensure_active(&cancelled)?;
            let snapshot = Arc::new(snapshot);
            versions.insert(hash, Arc::clone(&snapshot));
            Ok(snapshot)
        })
        .await
        .map_err(io::Error::other)?
    }

    /// Revalidate the installed content for hooks dispatched without a sealed
    /// launch root. Windows MCP hooks use this check before calling the existing
    /// session-scoped server; Windows command hooks use `verified_version`.
    pub(crate) async fn verify(&self) -> io::Result<()> {
        let trust = self.clone();
        // Receiver lifetime propagates cancellation even to a queued blocking job.
        let (cancelled, _cancel_on_drop) = tokio::sync::oneshot::channel::<()>();
        tokio::task::spawn_blocking(move || {
            let content_hash =
                super::plugin_fingerprint::plugin_content_hash(&trust.root, &|| {
                    cancelled.is_closed()
                })?;
            let cancelled = || cancelled.is_closed();
            ensure_active(&cancelled)?;
            if !trust.matches_for_execution(&content_hash, &cancelled)? {
                return Err(io::Error::other(
                    "plugin contents changed; hook approval required",
                ));
            }
            ensure_active(&cancelled)
        })
        .await
        .map_err(io::Error::other)?
    }

    pub(super) fn matches_for_listing(&self, content_hash: &str) -> io::Result<bool> {
        if self.trusted_hash != self.declaration_hash {
            return Ok(false);
        }
        if let Some(expected) = &self.trusted_content_hash {
            return Ok(expected == content_hash);
        }
        let Some(baseline) = &self.legacy_baseline else {
            return Ok(false);
        };
        // A declaration-only approval with no baseline is eligible for first-use
        // migration. Listing reports that state without pinning any contents.
        Ok(baseline.read()?.is_none_or(|expected| expected == content_hash))
    }

    fn matches_for_execution(
        &self,
        content_hash: &str,
        cancelled: &dyn Fn() -> bool,
    ) -> io::Result<bool> {
        if self.trusted_hash != self.declaration_hash {
            return Ok(false);
        }
        if let Some(expected) = &self.trusted_content_hash {
            if expected != content_hash {
                return Ok(false);
            }
            if let Some(baseline) = &self.legacy_baseline {
                // Keep the immutable pin for future legacy siblings/profiles, but
                // a migration failure does not invalidate explicit content consent.
                baseline.pin_from_modern_approval(content_hash, cancelled);
            }
            return Ok(true);
        }
        let Some(baseline) = &self.legacy_baseline else {
            return Ok(false);
        };
        baseline.matches_or_migrate(content_hash, cancelled)
    }
}

/// Coordinates first-use migration among the hooks of a plugin in one runtime.
/// This remembers migration work, never the result of fingerprinting.
#[derive(Debug)]
pub(super) struct LegacyTrustBaseline {
    path: AbsolutePathBuf,
    migration: Mutex<LegacyTrustMigration>,
}

#[derive(Debug, Default)]
struct LegacyTrustMigration {
    /// If persistence fails, legacy siblings must retry with the known pin,
    /// not claim a different bundle later in the same runtime.
    candidate: Option<String>,
    attempted_from_modern: bool,
}

impl PartialEq for LegacyTrustBaseline {
    fn eq(&self, other: &Self) -> bool {
        self.path == other.path
    }
}

impl Eq for LegacyTrustBaseline {}

impl LegacyTrustBaseline {
    pub(super) fn new(path: AbsolutePathBuf) -> Self {
        Self {
            path,
            migration: Mutex::new(LegacyTrustMigration::default()),
        }
    }

    fn read(&self) -> io::Result<Option<String>> {
        read_legacy_trust(&self.path)
    }

    fn pin_from_modern_approval(&self, current_hash: &str, cancelled: &dyn Fn() -> bool) {
        let Ok(mut migration) = self.migration.lock() else {
            return;
        };
        if migration.attempted_from_modern || cancelled() {
            return;
        }
        match self.pin(&mut migration, current_hash, cancelled) {
            Ok(_) => {}
            Err(err) if err.kind() == io::ErrorKind::Interrupted => return,
            Err(err) => tracing::warn!(
                path = %self.path.display(),
                %err,
                "failed to initialize legacy hook trust"
            ),
        }
        migration.attempted_from_modern = true;
    }

    fn matches_or_migrate(&self, current_hash: &str, cancelled: &dyn Fn() -> bool) -> io::Result<bool> {
        if let Some(expected) = self.read()? {
            return Ok(expected == current_hash);
        }
        let mut migration = self
            .migration
            .lock()
            .map_err(|_| io::Error::other("legacy hook trust migration lock was poisoned"))?;
        let pinned = self.pin(&mut migration, current_hash, cancelled)?;
        migration.attempted_from_modern = true;
        Ok(pinned == current_hash)
    }

    fn pin(
        &self,
        migration: &mut LegacyTrustMigration,
        current_hash: &str,
        cancelled: &dyn Fn() -> bool,
    ) -> io::Result<String> {
        ensure_active(cancelled)?;
        let candidate = migration.candidate.get_or_insert_with(|| current_hash.to_owned());
        let pinned = migrate_legacy_trust(&self.path, candidate, cancelled)?;
        migration.candidate = Some(pinned.clone());
        Ok(pinned)
    }
}

fn ensure_active(cancelled: &dyn Fn() -> bool) -> io::Result<()> {
    if cancelled() {
        Err(io::ErrorKind::Interrupted.into())
    } else {
        Ok(())
    }
}

pub(super) fn legacy_trust_path(
    stack: &ConfigLayerStack,
    plugin_id: &str,
) -> Option<AbsolutePathBuf> {
    // The base user config (lowest user layer) identifies the config home, so the
    // baseline is shared across profiles.
    let config_file = stack
        .get_user_layers(
            ConfigLayerStackOrdering::LowestPrecedenceFirst,
            /*include_disabled*/ true,
        )
        .into_iter()
        .find_map(|layer| match &layer.name {
            ConfigLayerSource::User { file, .. } => Some(file.clone()),
            _ => None,
        })?;
    let parent = config_file.parent()?;
    let mut identity = Sha256::new();
    for part in [
        config_file.as_path().as_os_str().as_encoded_bytes(),
        plugin_id.as_bytes(),
    ] {
        identity.update((part.len() as u64).to_le_bytes());
        identity.update(part);
    }
    let directory = parent.join(".hook-trust");
    let identity = identity.finalize();
    Some(directory.join(super::plugin_fingerprint::lower_hex(&identity)))
}

fn read_legacy_trust(path: &AbsolutePathBuf) -> io::Result<Option<String>> {
    match fs::read_to_string(path.as_path()) {
        Ok(baseline) => Ok(Some(baseline)),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err),
    }
}

fn migrate_legacy_trust(
    path: &AbsolutePathBuf,
    current_hash: &str,
    cancelled: &dyn Fn() -> bool,
) -> io::Result<String> {
    if let Some(baseline) = read_legacy_trust(path)? {
        return Ok(baseline);
    }
    ensure_active(cancelled)?;
    let directory = path
        .parent()
        .ok_or_else(|| io::Error::other("hook trust baseline has no parent"))?;
    fs::create_dir_all(directory.as_path())?;
    let mut temporary = tempfile::NamedTempFile::new_in(directory.as_path())?;
    temporary.write_all(current_hash.as_bytes())?;
    temporary.as_file().sync_all()?;
    ensure_active(cancelled)?;
    match temporary.persist_noclobber(path.as_path()) {
        Ok(_) => Ok(current_hash.to_owned()),
        Err(err) if err.error.kind() == io::ErrorKind::AlreadyExists => {
            fs::read_to_string(path.as_path())
        }
        Err(err) => Err(err.error),
    }
}
