//! Owns a context baseline that is staged but not yet installed.

use codex_model_client::client_common::ResponseAttemptIdentity;
use codex_protocol::protocol::ContextFragmentDigest;
use codex_protocol::protocol::TurnContextItem;
use codex_protocol::protocol::WorldStateItem;

use crate::context::world_state::WorldStateSnapshot;

#[derive(Clone)]
pub(crate) struct ContextBaselineCandidate {
    pub(crate) turn_context_item: TurnContextItem,
    pub(crate) world_state_snapshot: WorldStateSnapshot,
    pub(crate) world_state_item: Option<WorldStateItem>,
    pub(crate) fragment_digests: Vec<ContextFragmentDigest>,
    bound_attempt: Option<ResponseAttemptIdentity>,
}

impl ContextBaselineCandidate {
    pub(crate) fn full(
        turn_context_item: TurnContextItem,
        world_state_snapshot: WorldStateSnapshot,
        fragment_digests: Vec<ContextFragmentDigest>,
    ) -> Self {
        let world_state_item = Some(WorldStateItem::full(world_state_snapshot.clone().into_value()));
        Self::unbound(turn_context_item, world_state_snapshot, world_state_item, fragment_digests)
    }

    pub(crate) fn delta(
        turn_context_item: TurnContextItem,
        world_state_snapshot: WorldStateSnapshot,
        world_state_item: Option<WorldStateItem>,
        staged_world_state: Option<&WorldStateSnapshot>,
        fragment_digests: Vec<ContextFragmentDigest>,
    ) -> Self {
        // A delta against a staged snapshot cannot be replayed against the last
        // accepted snapshot. Persist the complete latest receipt on acceptance.
        if staged_world_state.is_some() {
            return Self::full(turn_context_item, world_state_snapshot, fragment_digests);
        }
        Self::unbound(turn_context_item, world_state_snapshot, world_state_item, fragment_digests)
    }

    fn unbound(
        turn_context_item: TurnContextItem,
        world_state_snapshot: WorldStateSnapshot,
        world_state_item: Option<WorldStateItem>,
        fragment_digests: Vec<ContextFragmentDigest>,
    ) -> Self {
        Self {
            turn_context_item,
            world_state_snapshot,
            world_state_item,
            fragment_digests,
            bound_attempt: None,
        }
    }

    pub(crate) fn bind(&mut self, sampling_request_id: &str, physical_attempt_id: &str) {
        self.bound_attempt = Some(ResponseAttemptIdentity {
            sampling_request_id: sampling_request_id.to_owned(),
            physical_attempt_id: physical_attempt_id.to_owned(),
        });
    }

    pub(crate) fn is_bound_to(&self, sampling_request_id: &str, physical_attempt_id: &str) -> bool {
        self.bound_attempt.as_ref().is_some_and(|bound| {
            bound.sampling_request_id == sampling_request_id
                && bound.physical_attempt_id == physical_attempt_id
        })
    }
}
