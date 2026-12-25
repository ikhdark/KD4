//! Per-path canonical publication ownership and pending-to-failed transitions.
use std::collections::BTreeMap;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Mutex as StdMutex;
use std::sync::OnceLock;

use crate::{CanonicalOutputArtifact, ReadToolOutputError, ToolOutputArtifactId};

// Capability publication and lookup should not share the index/eviction
// lock. The pending-to-failed transition still has one authority.
#[derive(Default)]
struct CanonicalRetentionRegistry {
    pending_canonical: BTreeMap<PathBuf, CanonicalRetentionOwners>,
    failed_canonical: BTreeMap<PathBuf, String>,
}

struct CanonicalRetentionOwners {
    newest: uuid::Uuid,
    in_flight: usize,
}

fn lock_canonical_retention_registry() -> std::sync::MutexGuard<'static, CanonicalRetentionRegistry> {
    static REGISTRY: OnceLock<StdMutex<CanonicalRetentionRegistry>> = OnceLock::new();
    REGISTRY
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The artifact owner, not a runtime cell, retains admission and failure state.
/// Reads stay thread-scoped and never wait for a stalled storage dependency.
pub fn reserve_canonical_retention(
    home: &Path,
    thread_id: &str,
    id: ToolOutputArtifactId,
) -> PendingCanonicalRetention {
    let path = home.join("tool-output").join(thread_id).join(format!("{id}.log"));
    let mut registry = lock_canonical_retention_registry();
    let owner = uuid::Uuid::now_v7();
    let pending = registry
        .pending_canonical
        .entry(path.clone())
        .or_insert(CanonicalRetentionOwners { newest: owner, in_flight: 0 });
    pending.newest = owner;
    pending.in_flight += 1;
    PendingCanonicalRetention { path, owner, settled: false }
}

pub struct PendingCanonicalRetention {
    path: PathBuf,
    owner: uuid::Uuid,
    settled: bool,
}

impl PendingCanonicalRetention {
    pub fn settle(mut self, artifact: &CanonicalOutputArtifact) {
        let failure = (!artifact.complete).then(|| {
            artifact.error.clone().unwrap_or_else(|| "canonical retention incomplete".into())
        });
        self.finish(failure);
        self.settled = true;
    }

    fn finish(&self, failure: Option<String>) {
        let mut registry = lock_canonical_retention_registry();
        let Some(pending) = registry.pending_canonical.get_mut(&self.path) else {
            return;
        };
        // Until all writers leave, a reader cannot treat absence as expiry.
        // A superseded owner's late failure cannot mask a newer success.
        let newest = pending.newest == self.owner;
        pending.in_flight -= 1;
        if pending.in_flight == 0 {
            registry.pending_canonical.remove(&self.path);
        }
        if newest {
            if let Some(error) = failure {
                registry.failed_canonical.insert(self.path.clone(), error);
                // Failed capabilities have bounded retention, like stored artifacts.
                while registry.failed_canonical.len() > 4_096 {
                    registry.failed_canonical.pop_first();
                }
            } else {
                registry.failed_canonical.remove(&self.path);
            }
        }
    }
}

fn retention_failed(error: impl std::fmt::Display) -> String {
    format!("canonical retention failed: {error}; do not replay effects")
}

pub(crate) fn observe_canonical_retention(path: &Path) -> Result<Option<ReadToolOutputError>, ReadToolOutputError> {
    let registry = lock_canonical_retention_registry();
    if registry.pending_canonical.contains_key(path) {
        return Err(ReadToolOutputError::StillWriting);
    }
    Ok(registry.failed_canonical.get(path).map(|error| ReadToolOutputError::Io(retention_failed(error))))
}

pub(crate) fn read_with_canonical_retention_failure<T>(
    result: Result<T, ReadToolOutputError>,
    failure: Option<ReadToolOutputError>,
    is_committed: impl FnOnce(&T) -> bool,
) -> Result<T, ReadToolOutputError> {
    // A failed duplicate create is not evidence that an already committed,
    // authenticated logical generation was lost. Do not fall through to an
    // unattached raw capture or treat absence as a successful read.
    match (result, failure) {
        (Ok(snapshot), Some(error)) if !is_committed(&snapshot) => Err(error),
        (Err(ReadToolOutputError::Expired), Some(error)) => Err(error),
        (result, _) => result,
    }
}

const RETENTION_OWNER_ENDED: &str =
    "canonical retention owner ended before settlement; do not replay effects";

impl Drop for PendingCanonicalRetention {
    fn drop(&mut self) {
        if !self.settled {
            self.finish(Some(
                RETENTION_OWNER_ENDED.into(),
            ));
        }
    }
}
