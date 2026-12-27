//! Bounded process-local history of committed edits, not ownership authority.
mod ownership_hints;

use std::borrow::Cow;
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};

use sha2::{Digest, Sha256};

use crate::{AppliedPatchDelta, AppliedPatchEndpoint};
pub use ownership_hints::CompetingChanges;
pub use ownership_hints::compact_change_ownership_hints;

const MAX_ENDPOINTS: usize = 2048;
static HISTORY: LazyLock<Mutex<History>> = LazyLock::new(|| Mutex::new(History::default()));

#[derive(Default)]
struct History {
    sequence: u64,
    unknown_since: u64,
    evicted: bool,
    edits: VecDeque<Arc<Edit>>,
    latest: HashMap<String, Arc<Edit>>,
}

struct Edit {
    sequence: u64,
    key: String,
    path: PathBuf,
    agent: Option<String>,
    operation: Option<String>,
    before: Option<String>,
    after: Option<String>,
    predecessor: Option<u64>,
    source_predecessor: Option<u64>,
    ambiguous: bool,
}

fn key(path: &Path) -> Option<Cow<'_, str>> {
    if !path.is_absolute() {
        return None;
    }
    // Endpoint URIs are supplied by the mutation owner. No filesystem reads,
    // path reservation or permissions are acquired by this journal.
    // Do not fold case: Windows can host case-sensitive directories. Unproven
    // aliases may miss a hint, but must never borrow another path's lineage.
    let text = path.to_str()?;
    // A backslash is a literal filename byte on Unix.
    if cfg!(windows) && text.contains('\\') {
        Some(Cow::Owned(text.replace('\\', "/")))
    } else {
        Some(Cow::Borrowed(text))
    }
}

fn hash(text: &str) -> String {
    hex::encode(Sha256::digest(text.as_bytes()))
}

struct PreparedEndpoint {
    path: PathBuf,
    before: Option<String>,
    after: Option<String>,
}

struct PreparedChange {
    endpoint: PreparedEndpoint,
    destination: Option<PreparedEndpoint>,
}

impl History {
    fn push(
        &mut self,
        endpoint: PreparedEndpoint,
        agent: Option<&str>,
        operation: Option<&str>,
        exact: bool,
        source_predecessor: Option<u64>,
    ) -> Option<u64> {
        let PreparedEndpoint {
            path,
            before,
            after,
        } = endpoint;
        let key = key(&path)?.into_owned();
        self.sequence = self.sequence.saturating_add(1);
        let previous = self.latest.get(&key);
        let predecessor = previous.map(|edit| edit.sequence);
        let ambiguous = !exact
            || agent.is_none()
            || operation.is_none()
            || previous.is_some_and(|edit| {
                edit.after != before || edit.ambiguous || edit.sequence <= self.unknown_since
            });
        if self.edits.len() == MAX_ENDPOINTS
            && let Some(evicted) = self.edits.pop_front()
        {
            if self.latest.get(&evicted.key).is_some_and(|edit| Arc::ptr_eq(edit, &evicted)) {
                self.latest.remove(&evicted.key);
            }
            self.evicted = true;
        }
        let edit = Arc::new(Edit {
            sequence: self.sequence,
            key: key.clone(),
            path,
            before,
            after,
            agent: agent.map(str::to_owned),
            operation: operation.map(str::to_owned),
            predecessor,
            source_predecessor,
            ambiguous,
        });
        self.edits.push_back(Arc::clone(&edit));
        self.latest.insert(key, edit);
        Some(self.sequence)
    }
}

/// Opaque/unrecorded mutation invalidates confidence, never deletes historical
/// lineage. The next query still requires fresh observed bytes from its caller.
pub fn invalidate_change_ownership_hints() {
    let mut history = HISTORY
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    history.unknown_since = history.sequence;
}

impl AppliedPatchDelta {
    /// Prepare digest-only edits without touching the shared history. The
    /// returned operation synchronously appends the whole delta in commit order.
    pub fn prepare_change_provenance(&self) -> impl FnOnce(Option<&str>, Option<&str>) + use<> {
        let exact = self.is_exact();
        let changes = self
            .changes()
            .iter()
            .map(|change| {
                let after_hash = |text: &str| {
                    change.write_receipt
                        .as_ref()
                        .map_or_else(|| hash(text), |receipt| receipt.sha256.clone())
                };
                let prepare = |endpoint: AppliedPatchEndpoint<'_>| PreparedEndpoint {
                    path: self.endpoint_path(endpoint.path),
                    before: endpoint.before.map(hash),
                    after: endpoint.after.map(after_hash),
                };
                let endpoints = change.endpoints();
                PreparedChange {
                    endpoint: prepare(endpoints.source),
                    destination: endpoints.destination.map(prepare),
                }
            })
            .collect::<Vec<_>>();
        move |agent, operation| {
            let mut history = HISTORY
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !exact {
                history.unknown_since = history.sequence;
            }
            for PreparedChange {
                endpoint,
                destination,
            } in changes
            {
                let source_sequence =
                    history.push(endpoint, agent, operation, exact, /*source_predecessor*/ None);
                if let Some(destination) = destination {
                    history.push(destination, agent, operation, exact, source_sequence);
                }
            }
        }
    }
}
