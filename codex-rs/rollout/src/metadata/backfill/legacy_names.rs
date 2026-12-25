//! Owns copying recorded thread names into the index rows of one batch.

use std::collections::HashMap;
use std::collections::HashSet;

use codex_protocol::ThreadId;
use tracing::warn;

use super::BackfillPass;
use super::discovery::BackfillRolloutPath;

const COVERAGE_NOT_WITHDRAWN: &str = "failed to withdraw invalid thread index name coverage";

/// Return None when the names could not be settled; coverage is then withdrawn.
pub(super) async fn refresh_legacy_names(
    pass: BackfillPass<'_>,
    batch: &[BackfillRolloutPath],
) -> Option<HashMap<ThreadId, Option<String>>> {
    let BackfillPass { runtime, codex_home, claim, .. } = pass;
    // The legacy names file is an input to the existing background pass,
    // never to list/search. Refresh fallback names for known IDs even when
    // their rollout bytes are unchanged.
    let ids = batch.iter().filter_map(|rollout| rollout.filename_id).collect::<HashSet<_>>();
    let mut names = match crate::session_index::find_thread_names_by_ids(codex_home, &ids).await {
        Ok(names) => names,
        Err(error) => {
            warn!(target: crate::metadata::LOG_TARGET, %error, "thread index compatibility names remain unreadable");
            if let Err(invalidation) = runtime.invalidate_backfill_coverage(claim).await {
                warn!(target: crate::metadata::LOG_TARGET, %invalidation, "{COVERAGE_NOT_WITHDRAWN}");
            }
            return None;
        }
    };
    let legacy_names = ids
        .into_iter()
        .map(|id| (id, names.remove(&id)))
        .collect::<HashMap<_, _>>();
    if let Err(error) = runtime.update_backfill_legacy_names(claim, &legacy_names).await {
        warn!(target: crate::metadata::LOG_TARGET, %error, "failed to settle thread index compatibility names");
        if let Err(invalidation) = runtime.invalidate_backfill_coverage(claim).await {
            warn!(target: crate::metadata::LOG_TARGET, %invalidation, "{COVERAGE_NOT_WITHDRAWN}");
        }
        return None;
    }
    Some(legacy_names)
}
