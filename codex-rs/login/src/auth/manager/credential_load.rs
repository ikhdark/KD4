//! Owns loading stored credentials into the cache, including failed or superseded loads.

use std::fmt::Debug;
use std::time::Duration;
use std::time::Instant;

use codex_protocol::auth::AuthMode;

use crate::auth::storage::AuthFileSizeError;
use super::AuthManager;
use super::CachedAuth;
use super::credentials::CodexAuth;
use super::policy::is_auth_policy_denial;

pub(super) enum ReloadOutcome {
    /// Reload was performed and the cached auth changed
    ReloadedChanged,
    /// Reload was performed and the cached auth remained the same
    ReloadedNoChange,
    /// Reload was skipped (missing or mismatched account id)
    Skipped,
}

/// How long an unbroken run of credential read or parse failures may keep the
/// cached identity as its anchor. Covers a file being replaced or a Windows
/// sharing violation; a failure that outlasts it is persistent and publishes
/// as a logout, as every such failure did before anchoring.
const AUTH_LOAD_ANCHOR_GRACE: Duration = Duration::from_secs(10);

/// A recorded credential load failure. Dispatch fails closed while one exists.
#[derive(Clone, Debug)]
pub(super) struct AuthLoadFailure {
    /// Last load attempt; gates the next retry from `auth()`.
    pub(super) attempted_at: Instant,
    /// Start of the unbroken run of read or parse failures; bounds how long the
    /// anchor is kept. `None` while only busy transactions have been observed.
    pub(super) since: Option<Instant>,
    pub(super) kind: std::io::ErrorKind,
    pub(super) message: String,
    pub(super) file_size_error: Option<AuthFileSizeError>,
}

impl AuthManager {
    /// Reloads auth from the active source. Returns whether the auth value changed.
    /// A transient load failure keeps the cached identity (see `record_load_failure`).
    pub async fn reload(&self) -> bool {
        tracing::info!(target: super::LOG_TARGET, "Reloading auth");
        self.reload_with(/*keep_anchor*/ true).await.is_ok_and(|(changed, _)| changed)
    }

    /// Reload after an explicit login publishes new credentials or a logout
    /// retires stored credentials. A failed load, including a busy store, must
    /// not keep the previous identity as an anchor.
    pub async fn reload_after_identity_transition(&self) -> std::io::Result<Option<AuthMode>> {
        tracing::info!(target: super::LOG_TARGET, "Reloading auth after explicit identity transition");
        self.reload_with(/*keep_anchor*/ false).await.map(|(_, mode)| mode)
    }

    async fn reload_with(&self, keep_anchor: bool) -> std::io::Result<(bool, Option<AuthMode>)> {
        let started = self.start_load_publication(keep_anchor)?;
        match self.load_auth().await {
            Ok(auth) => {
                let mode = auth.as_ref().map(CodexAuth::auth_mode);
                match self.publish_loaded_auth(auth, started) {
                    Ok((changed, _)) => Ok((changed, mode)),
                    Err(err) => {
                        if !keep_anchor {
                            self.record_load_failure(&err, started, keep_anchor);
                        }
                        Err(err)
                    }
                }
            }
            Err(err) => {
                let changed = self.record_load_failure(&err, started, keep_anchor);
                if keep_anchor {
                    Ok((changed, None))
                } else {
                    Err(err)
                }
            }
        }
    }

    /// Retries a failed credential load from `auth()`. Same publication rules
    /// as `reload()`; logged separately so the retry path is attributable.
    pub(super) async fn retry_failed_auth_load(&self) {
        tracing::info!(target: super::LOG_TARGET, "Retrying failed auth load");
        let Ok(started) = self.load_publication_revision() else {
            return;
        };
        match self.load_auth().await {
            Ok(auth) => {
                if let Ok((changed, _)) = self.publish_loaded_auth(auth, started) {
                    tracing::info!(target: super::LOG_TARGET, "Reloaded auth after failed load, changed: {changed}");
                }
            }
            Err(err) => {
                self.record_load_failure(&err, started, /*keep_anchor*/ true);
            }
        }
    }

    /// Distinguishes missing credentials from an unavailable or malformed store.
    pub fn check_auth_load(&self) -> std::io::Result<()> {
        let cached = self.read_cache()?;
        Self::check_cached_auth_load(&cached)
    }

    pub(super) fn check_cached_auth_load(cached: &CachedAuth) -> std::io::Result<()> {
        if let Some(failure) = cached.load_error.as_ref() {
            if let Some(error) = failure.file_size_error {
                return Err(error.into_io());
            }
            return Err(std::io::Error::new(
                failure.kind,
                format!("credentials unavailable: {}", failure.message),
            ));
        }
        Ok(())
    }

    pub(super) fn load_publication_revision(&self) -> std::io::Result<u64> {
        Ok(self.read_cache()?.load_publications)
    }

    fn start_load_publication(&self, keep_anchor: bool) -> std::io::Result<u64> {
        if keep_anchor {
            return self.load_publication_revision();
        }
        // The explicit transition already replaced or retired the store's old
        // identity. Fence reloads that read that predecessor before this point.
        let mut cached = self.state.inner.write()
            .map_err(|_| std::io::Error::other("auth lock is poisoned"))?;
        Self::advance_load_retirement(&mut cached);
        cached.load_error = Some(AuthLoadFailure {
            attempted_at: Instant::now(),
            since: None,
            kind: std::io::ErrorKind::WouldBlock,
            message: "authentication transition is publishing credentials".into(),
            file_size_error: None,
        });
        Ok(cached.load_publications)
    }

    pub(super) fn advance_load_retirement(cached: &mut CachedAuth) {
        cached.load_publications += 1;
        cached.last_load_retirement = cached.load_publications;
    }

    /// Publishes success and clears its load error in the same critical
    /// section. A superseded load must not undo an explicit identity transition
    /// or a logout published by the load recorder. The second result tracks
    /// refresh changes.
    fn publish_loaded_auth(
        &self,
        auth: Option<CodexAuth>,
        started: u64,
    ) -> std::io::Result<(bool, bool)> {
        let mut cached = self.state.inner.write()
            .map_err(|_| std::io::Error::other("auth lock is poisoned"))?;
        Self::check_load_publication(&cached, started)?;
        if cached.load_publications != started {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "newer authentication was published while credentials were loading",
            ));
        }
        if auth.as_ref().and_then(CodexAuth::lifecycle_id).is_some_and(|lifecycle| {
            cached.retired_managed_lifecycles.contains(&lifecycle)
        }) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "retired credentials remain in storage",
            ));
        }
        let result = self.publish_auth_locked(&mut cached, auth);
        drop(cached);
        Self::trace_auth_publication(result.0);
        Ok(result)
    }

    pub(super) fn check_load_publication(cached: &CachedAuth, started: u64) -> std::io::Result<()> {
        if started < cached.last_load_retirement {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "authentication was retired while credentials were loading",
            ));
        }
        Ok(())
    }

    /// Records a failed credential load and keeps dispatch fail-closed. A read
    /// or parse failure is not a logout: the cached identity stays as the
    /// anchor, so a store that is briefly unreadable while being replaced does
    /// not move the policy epoch. A policy denial, a run of read or parse
    /// failures older than `AUTH_LOAD_ANCHOR_GRACE`, or `keep_anchor == false`
    /// publishes a logout. Store contention leaves the identity anchored and
    /// does not count towards that run. A policy denial takes precedence over an overlapping success,
    /// but even a denial cannot cross an identity retirement fence.
    /// Returns whether cached auth changed.
    fn record_load_failure(&self, err: &std::io::Error, started: u64, keep_anchor: bool) -> bool {
        let policy_denied = is_auth_policy_denial(err);
        let busy = err.kind() == std::io::ErrorKind::WouldBlock;
        let Ok(mut cached) = self.state.inner.write() else {
            return false;
        };
        if started < cached.last_load_retirement
            || (!policy_denied && cached.load_publications != started)
        {
            return false;
        }
        let now = Instant::now();
        let run_start = cached.load_error.as_ref().and_then(|failure| failure.since);
        let since = if busy {
            run_start
        } else {
            Some(run_start.unwrap_or(now))
        };
        cached.load_error = Some(AuthLoadFailure {
            attempted_at: now,
            since,
            kind: err.kind(),
            message: err.to_string(),
            file_size_error: AuthFileSizeError::from_io(err),
        });
        if keep_anchor
            && !policy_denied
            && (busy
                || since.is_none_or(|since| now.duration_since(since) < AUTH_LOAD_ANCHOR_GRACE))
        {
            return false;
        }
        Self::advance_load_retirement(&mut cached);
        let (changed, _) = self.set_cached_auth_locked(&mut cached, None);
        drop(cached);
        Self::trace_auth_publication(changed);
        if changed && policy_denied {
            tracing::info!(target: super::LOG_TARGET, "Stored credentials are denied by login policy; logged out");
        } else if changed && keep_anchor {
            tracing::info!(target: super::LOG_TARGET, "Credential load failure persisted past the anchor grace; logged out");
        }
        changed
    }

    pub(super) async fn reload_if_account_id_matches(
        &self,
        expected_account_id: Option<&str>,
    ) -> std::io::Result<ReloadOutcome> {
        let expected_account_id = match expected_account_id {
            Some(account_id) => account_id,
            None => {
                tracing::info!(target: super::LOG_TARGET, "Skipping auth reload because no account id is available.");
                return Ok(ReloadOutcome::Skipped);
            }
        };

        let started = self.load_publication_revision()?;
        let new_auth = match self.load_auth().await {
            Ok(auth) => auth,
            Err(err) => {
                // Preserve the recovery identity and its revision for a
                // transient failure, but keep dispatch fail-closed until a
                // successful credential load. A policy denial or a
                // persistent failure publishes a logout.
                self.record_load_failure(&err, started, /*keep_anchor*/ true);
                return Err(err);
            }
        };
        let new_account_id = new_auth.as_ref().and_then(CodexAuth::get_account_id);

        if new_account_id.as_deref() != Some(expected_account_id) {
            let found_account_id = new_account_id.as_deref().unwrap_or("unknown");
            tracing::info!(
                target: super::LOG_TARGET, "Skipping auth reload due to account id mismatch (expected: {expected_account_id}, found: {found_account_id})"
            );
            return Ok(ReloadOutcome::Skipped);
        }

        tracing::info!(target: super::LOG_TARGET, "Reloading auth for account {expected_account_id}");
        let (_, refresh_changed) = self.publish_loaded_auth(new_auth, started)?;
        Ok(if refresh_changed {
            ReloadOutcome::ReloadedChanged
        } else {
            ReloadOutcome::ReloadedNoChange
        })
    }
}
