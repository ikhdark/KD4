//! Verifies plugin contents against their approval at execution.
//!
//! Runtime discovery declares approvals without scanning bundles. It binds
//! execution to a sealed version, coalescing preparation per root and approved
//! digest. An approval without a content digest authorizes nothing.
//! Ported from upstream 2bf2bdf82c ("Bind plugin hook approval to plugin contents").

pub(super) mod fingerprint;
pub(super) mod snapshot;

use std::io;
use std::sync::Arc;

use codex_utils_absolute_path::AbsolutePathBuf;

const CONTENTS_CHANGED: &str = "plugin contents changed; hook approval required";

#[derive(Debug, Default)]
pub(super) struct PluginVersionCache {
    versions: Arc<tokio::sync::Mutex<std::collections::HashMap<String, Arc<snapshot::PluginSnapshot>>>>,
}

#[derive(Debug, Clone)]
pub(crate) struct PluginHookTrust {
    pub(super) root: AbsolutePathBuf,
    pub(super) declaration_hash: String,
    pub(super) trusted_hash: String,
    pub(super) trusted_content_hash: Option<String>,
    pub(super) version_cache: Arc<PluginVersionCache>,
}

impl PartialEq for PluginHookTrust {
    fn eq(&self, other: &Self) -> bool {
        self.root == other.root
            && self.declaration_hash == other.declaration_hash
            && self.trusted_hash == other.trusted_hash
            && self.trusted_content_hash == other.trusted_content_hash
    }
}

impl Eq for PluginHookTrust {}

impl PluginHookTrust {
    pub(super) async fn verified_version(
        &self,
    ) -> io::Result<Arc<snapshot::PluginSnapshot>> {
        if self.trusted_hash != self.declaration_hash {
            return Err(io::Error::other("plugin hook declaration changed; approval required"));
        }
        let trust = self.clone();
        let mut versions = Arc::clone(&self.version_cache.versions).lock_owned().await;
        let (cancelled, _cancel_on_drop) = tokio::sync::oneshot::channel::<()>();
        tokio::task::spawn_blocking(move || {
            let cancelled = || cancelled.is_closed();
            ensure_active(&cancelled)?;
            // The key names the approved sealed content, not the mutable
            // installation. A new approval cannot reuse a previous digest.
            if let Some(hash) = &trust.trusted_content_hash
                && let Some(snapshot) = versions.get(hash)
            {
                return Ok(Arc::clone(snapshot));
            }

            let (snapshot, hash) = snapshot::PluginSnapshot::stage(&trust.root, &cancelled)?;
            ensure_active(&cancelled)?;
            if !trust.matches(&hash) {
                return Err(io::Error::other(CONTENTS_CHANGED));
            }
            let snapshot = Arc::new(snapshot);
            versions.insert(hash, Arc::clone(&snapshot));
            Ok(snapshot)
        })
        .await
        .map_err(io::Error::other)?
    }

    /// Revalidate the installed content for hooks dispatched without a sealed
    /// launch root. MCP hooks use this check before calling the existing
    /// session-scoped server; command hooks use `verified_version`.
    pub(crate) async fn verify(&self) -> io::Result<()> {
        let trust = self.clone();
        // Receiver lifetime propagates cancellation even to a queued blocking job.
        let (cancelled, _cancel_on_drop) = tokio::sync::oneshot::channel::<()>();
        tokio::task::spawn_blocking(move || {
            let content_hash =
                fingerprint::plugin_content_hash(&trust.root, &|| {
                    cancelled.is_closed()
                })?;
            let cancelled = || cancelled.is_closed();
            ensure_active(&cancelled)?;
            if !trust.matches(&content_hash) {
                return Err(io::Error::other(CONTENTS_CHANGED));
            }
            Ok(())
        })
        .await
        .map_err(io::Error::other)?
    }

    pub(super) fn matches(&self, content_hash: &str) -> bool {
        self.trusted_hash == self.declaration_hash
            && self.trusted_content_hash.as_deref() == Some(content_hash)
    }
}

fn ensure_active(cancelled: &dyn Fn() -> bool) -> io::Result<()> {
    if cancelled() {
        Err(io::ErrorKind::Interrupted.into())
    } else {
        Ok(())
    }
}
