//! Owns approvals remembered for the session.

use std::collections::HashMap;
use std::fmt::Debug;

use codex_protocol::protocol::ReviewDecision;
use futures::Future;
use serde::Serialize;

use crate::state::SessionServices;

#[derive(Clone, Default, Debug)]
pub(crate) struct ApprovalStore {
    // Store serialized keys for generic caching across requests.
    map: HashMap<String, ReviewDecision>,
}

impl ApprovalStore {
    fn serialized_key<K>(tool_name: &str, key: &K) -> Option<String>
    where
        K: Serialize,
    {
        serde_json::to_string(&(1_u8, tool_name, std::any::type_name::<K>(), key)).ok()
    }

    pub fn get<K>(&self, tool_name: &str, key: &K) -> Option<ReviewDecision>
    where
        K: Serialize,
    {
        let s = Self::serialized_key(tool_name, key)?;
        self.map.get(&s).cloned()
    }

    pub fn put<K>(&mut self, tool_name: &str, key: K, value: ReviewDecision)
    where
        K: Serialize,
    {
        if let Some(s) = Self::serialized_key(tool_name, &key) {
            self.map.insert(s, value);
        }
    }
}

pub(crate) struct ApprovalResolution {
    pub decision: ReviewDecision,
    pub source: codex_otel::ToolDecisionSource,
}

impl ApprovalResolution {
    pub(crate) fn preapproved() -> Self {
        Self {
            decision: ReviewDecision::Approved,
            source: codex_otel::ToolDecisionSource::Config,
        }
    }

    fn response(decision: ReviewDecision) -> Self {
        // Abort can be synthesized by a lost approval receiver; it does not
        // demonstrate a decision by the user.
        let source = if matches!(decision, ReviewDecision::Abort) {
            codex_otel::ToolDecisionSource::ApprovalChannel
        } else {
            codex_otel::ToolDecisionSource::User
        };
        Self { decision, source }
    }
}

/// Takes approval keys and returns both the decision and its origin.
/// There will be one key in most cases, but apply_patch can modify multiple files at once.
///
/// - If all keys are already approved for session, we skip prompting.
/// - If the user approves for session, we store the decision for each key individually
///   so future requests touching any subset can also skip prompting.
pub(crate) async fn with_cached_approval<K, F, Fut>(
    services: &SessionServices,
    // Name of the tool, used for metrics collection.
    tool_name: &str,
    keys: Vec<K>,
    fetch: F,
) -> ApprovalResolution
where
    K: Serialize,
    F: FnOnce() -> Fut,
    Fut: Future<Output = ReviewDecision>,
{
    // To be defensive here, don't bother with checking the cache if keys are empty.
    if keys.is_empty() {
        return ApprovalResolution::response(fetch().await);
    }

    // Reuse each serialized key if the user grants session approval. Keep failed
    // serializations as misses so they can never accidentally authorize a call.
    let serialized_keys = keys
        .iter()
        .map(|key| ApprovalStore::serialized_key(tool_name, key))
        .collect::<Vec<_>>();
    let already_approved = {
        let store = services.tool_approvals.lock().await;
        serialized_keys.iter().all(|key| {
            matches!(
                key.as_ref().and_then(|key| store.map.get(key)),
                Some(ReviewDecision::ApprovedForSession)
            )
        })
    };

    if already_approved {
        return ApprovalResolution {
            decision: ReviewDecision::ApprovedForSession,
            source: codex_otel::ToolDecisionSource::CachedApproval,
        };
    }

    let decision = fetch().await;

    services.session_telemetry.counter(
        "codex.approval.requested",
        /*inc*/ 1,
        &[
            ("tool", tool_name),
            ("approved", decision.to_opaque_string()),
        ],
    );

    if matches!(decision, ReviewDecision::ApprovedForSession) {
        let mut store = services.tool_approvals.lock().await;
        for key in serialized_keys.into_iter().flatten() {
            store.map.insert(key, ReviewDecision::ApprovedForSession);
        }
    }

    ApprovalResolution::response(decision)
}
