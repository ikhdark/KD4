//! Owns what context the model is known to have received already.

use std::sync::Arc;

use codex_protocol::protocol::TurnContextItem;
use codex_protocol::protocol::WorldStateItem;

use crate::context::ContextualUserFragment;
use crate::context::world_state::WorldState;
use crate::context::world_state::WorldStateSnapshot;
use super::ContextManager;

#[derive(Debug, Clone, Default)]
pub(super) enum RealizedContextBaseline {
    Known(Arc<TurnContextItem>),
    #[default]
    Unknown,
}

impl ContextManager {
    pub fn set_reference_context_item(&mut self, item: Option<TurnContextItem>) {
        self.realized_context_baseline = item.map_or(RealizedContextBaseline::Unknown, |item| {
            RealizedContextBaseline::Known(Arc::new(item))
        });
    }

    pub fn reference_context_item(&self) -> Option<TurnContextItem> {
        match &self.realized_context_baseline {
            RealizedContextBaseline::Known(item) => Some(item.as_ref().clone()),
            RealizedContextBaseline::Unknown => None,
        }
    }

    pub fn has_reference_context_item(&self) -> bool {
        matches!(
            self.realized_context_baseline,
            RealizedContextBaseline::Known(_)
        )
    }

    pub fn update_world_state(
        &mut self,
        world_state: &WorldState,
    ) -> (Vec<Box<dyn ContextualUserFragment>>, Option<WorldStateItem>) {
        let (fragments, snapshot) = world_state
            .render_history_diff_with_snapshot(self.world_state_baseline.as_deref(), &self.items);
        let rollout_item = self.world_state_baseline.as_ref().map_or_else(
            || Some(WorldStateItem::full(snapshot.clone().into_value())),
            |previous| {
                snapshot
                    .merge_patch_from(previous.as_ref())
                    .map(WorldStateItem::patch)
            },
        );
        self.world_state_baseline = Some(Arc::new(snapshot));
        (fragments, rollout_item)
    }

    pub fn set_world_state_baseline(&mut self, snapshot: WorldStateSnapshot) {
        self.world_state_baseline = Some(Arc::new(snapshot));
    }

    pub fn world_state_baseline(&self) -> Option<WorldStateSnapshot> {
        self.world_state_baseline
            .as_ref()
            .map(|snapshot| snapshot.as_ref().clone())
    }

    pub fn mark_realized_context_unknown(&mut self) {
        self.realized_context_baseline = RealizedContextBaseline::Unknown;
        self.world_state_baseline = None;
    }
}
