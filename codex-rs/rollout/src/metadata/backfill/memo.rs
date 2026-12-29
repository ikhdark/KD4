//! Owns which earlier read outcomes a later pass may reuse.

use std::collections::HashMap;
use std::path::Path;
use std::path::PathBuf;

use crate::metadata::backfill::discovery::BackfillDiscovery;
use crate::metadata::source_fence::RolloutSourceVersion;

/// Outcomes one runtime already settled, keyed by discovered rollout path.
#[derive(Default)]
pub(crate) struct BackfillMemo {
    pub(super) entries: HashMap<PathBuf, BackfillMemoEntry>,
    pub(super) last_pass: Option<PassRemainder>,
    pub(super) discovery: Option<BackfillDiscovery>,
}

/// What a pass that claimed the backfill lease left unsettled.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PassRemainder {
    /// Every rollout after the checkpoint settled, as an index row or as unreadable.
    Settled,
    /// Discovery retained a traversal cursor after a bounded slice. The caller
    /// may continue with this memo while its overall deadline permits.
    DiscoveryPending,
    /// The bounded pass stopped with work left; its checkpoint is durable.
    Stopped,
    /// A failure a retry may resolve remains.
    Unresolved,
}

pub(in crate::metadata) struct BackfillMemoEntry {
    /// The file that alone decides this outcome. `None` when something else also does,
    /// or when the file has no identity to compare: read it again in the next pass.
    pub(super) source: Option<RolloutSourceVersion>,
    pub(super) outcome: BackfillMemoOutcome,
}

#[derive(Clone, PartialEq, Eq)]
pub(in crate::metadata) enum BackfillMemoOutcome {
    /// Reconciled with canonical session metadata.
    Settled,
    /// The bytes on disk yield no canonical metadata, for this reason.
    Unreadable(String),
}

impl BackfillMemo {
    /// Returns the last outcome only while its input still matches.
    pub(super) fn reusable_outcome(
        &self,
        path: &Path,
        source: &RolloutSourceVersion,
    ) -> Option<&BackfillMemoOutcome> {
        let entry = self.entries.get(path)?;
        (entry.source.as_ref() == Some(source)).then_some(&entry.outcome)
    }

    /// The rollouts settled as unreadable, in path order.
    pub(super) fn unreadable_rollouts(&self) -> Vec<codex_state::UnreadableRollout> {
        let mut rollouts = self
            .entries
            .iter()
            .filter_map(|(path, entry)| match &entry.outcome {
                BackfillMemoOutcome::Settled => None,
                BackfillMemoOutcome::Unreadable(cause) => Some(codex_state::UnreadableRollout {
                    path: path.clone(),
                    cause: cause.clone(),
                }),
            })
            .collect::<Vec<_>>();
        rollouts.sort_by(|left, right| left.path.cmp(&right.path));
        rollouts
    }

    /// What the latest [`backfill_sessions_until`] call left unsettled; `None`
    /// when that call did not claim the lease and run a pass.
    pub(crate) fn last_pass_remainder(&self) -> Option<PassRemainder> {
        self.last_pass
    }
}

pub(in crate::metadata) fn apply_backfill_memo_updates(
    memo: &mut BackfillMemo,
    updates: &mut Vec<(PathBuf, Option<BackfillMemoEntry>)>,
) {
    for (path, entry) in updates.drain(..) {
        match entry {
            Some(entry) => {
                memo.entries.insert(path, entry);
            }
            None => {
                memo.entries.remove(&path);
            }
        }
    }
}
