//! WorldState: registration of sections plus the budgeted rendering pass.

mod agents_md;
mod apps_instructions;
mod environment;
mod environment_time;
mod merge_patch;
mod nested_agents_md;
mod plugins_instructions;
mod retained_delivery;
mod section;
mod snapshot;
mod subagents;
mod task_state;

pub use agents_md::AgentsMdState;
pub use apps_instructions::AppsInstructionsState;
pub use crate::context::world_state::environment_time::EnvironmentTimeState;
pub use environment::EnvironmentsState;
pub use nested_agents_md::NestedAgentsMdDocument;
pub use nested_agents_md::NestedAgentsMdState;
pub use plugins_instructions::PluginsInstructionsState;
pub use subagents::SubagentsState;
pub use task_state::TaskState;

use crate::context::ContextualUserFragment;
use codex_context_fragments::ModelContextBudget;
use codex_context_fragments::RenderedContextFragment;
use codex_protocol::models::ResponseItem;
use indexmap::IndexMap;
use serde_json::Value;
use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;
pub use section::PreviousSectionState;
pub use section::RetainedSectionContext;
pub use section::WorldStateSection;
pub use snapshot::WorldStateSnapshot;
use retained_delivery::delivery_digest;
use retained_delivery::retained_texts;
use section::ErasedWorldStateSection;
use section::PreparedSnapshot;
use section::SectionHistory;
use section::SectionRender;
use section::serialize_snapshot;

/// Live model-visible state, keyed by the same stable section IDs used in rollouts.
#[derive(Default)]
pub struct WorldState {
    sections: IndexMap<&'static str, std::sync::Arc<dyn ErasedWorldStateSection>>,
}

impl fmt::Debug for WorldState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WorldState")
            .field("section_count", &self.sections.len())
            .finish()
    }
}

type WorldStateFragments = Vec<(&'static str, Box<dyn ContextualUserFragment>)>;

impl WorldState {
    pub fn add_section<S: WorldStateSection>(&mut self, section: S) {
        assert!(
            !self.sections.contains_key(S::ID),
            "duplicate world-state section ID: {}",
            S::ID
        );
        self.sections.insert(S::ID, std::sync::Arc::new(section));
    }


    pub fn snapshot(&self) -> WorldStateSnapshot {
        WorldStateSnapshot {
            sections: self
                .sections
                .iter()
                .filter_map(|(id, section)| {
                    section
                        .snapshot()
                        .map(|snapshot| ((*id).to_string(), Arc::new(snapshot)))
                })
                .collect(),
        }
    }


    /// Keep producer identity for bootstrap layout without changing admission order.
    pub fn render_full_with_snapshot(
        &self,
        retained_items: &[ResponseItem],
    ) -> (WorldStateFragments, WorldStateSnapshot) {
        let mut fragments = Vec::new();
        let snapshot = self.render_with(
            None,
            |_| SectionHistory::Full(retained_items),
            |id, fragment| fragments.push((id, fragment)),
        );
        (fragments, snapshot)
    }




    pub fn render_history_diff_with_snapshot(
        &self,
        previous: Option<&WorldStateSnapshot>,
        items: &[ResponseItem],
    ) -> (Vec<Box<dyn ContextualUserFragment>>, WorldStateSnapshot) {
        let mut fragments = Vec::new();
        let snapshot = self.render_with(
            previous,
            |id| SectionHistory::Retained {
                snapshot: previous.and_then(|previous| previous.section(id)),
                items,
            },
            |_, fragment| fragments.push(fragment),
        );
        (fragments, snapshot)
    }

    fn render_with<'a>(
        &self,
        previous_snapshot: Option<&WorldStateSnapshot>,
        mut history: impl FnMut(&str) -> SectionHistory<'a>,
        mut emit: impl FnMut(&'static str, Box<dyn ContextualUserFragment>),
    ) -> WorldStateSnapshot {
        let mut budget = ModelContextBudget::default();
        let mut sections = BTreeMap::new();
        let mut ordered = self.sections.iter().collect::<Vec<_>>();
        ordered.sort_by_key(|(_, section)| !section.required());
        for (id, section) in ordered {
            let _render_span =
                tracing::trace_span!(target: "codex_core::context::world_state", "world_state.render_section", section_id = *id).entered();
            let SectionRender {
                previous,
                snapshot: prepared_snapshot,
                fragments: delivery,
            } = section.render_fragments(history(id));
            let rejected_snapshot = match &previous {
                PreviousSectionState::Known(previous) => Some(*previous),
                PreviousSectionState::Absent | PreviousSectionState::Unknown => None,
            };
            let required = section.required();
            let mut rendered = Vec::with_capacity(delivery.len());
            let mut candidate_budget = budget.clone();
            let mut fits = true;
            for fragment in &delivery {
                let allowance = if required { usize::MAX } else { candidate_budget.remaining_bytes() };
                let Some(text) = render_world_state_candidate(fragment.as_ref(), allowance) else {
                    fits = false;
                    break;
                };
                fits &= candidate_budget.try_take(&text);
                rendered.push(text);
            }
            let mut delivered_digest = None;
            let snapshot_advanced = if delivery
                .iter()
                .any(|fragment| !matches!(fragment.role(), "developer" | "user"))
            {
                tracing::warn!(target: "codex_core::context::world_state",
                    section_id = *id,
                    "world-state section used an unsupported model-context role"
                );
                false
            } else {
                if !fits && !required {
                    false
                } else {
                    if fits {
                        budget = candidate_budget;
                    } else {
                        // Required instructions/execution facts remain whole. The existing
                        // request-level token limit handles overflow; optional catalogs yield.
                        budget = ModelContextBudget::new(0);
                    }
                    for (fragment, rendered) in delivery.into_iter().zip(rendered) {
                        if section.records_delivery() {
                            delivered_digest = Some(delivery_digest(&rendered));
                        }
                        let role = fragment.role();
                        emit(id, Box::new(RenderedContextFragment::new(role, rendered)));
                    }
                    true
                }
            };

            if matches!(prepared_snapshot, PreparedSnapshot::ReusePrevious) {
                // resolve_previous validated the retained delivery receipt.
                let accepted = previous_snapshot
                    .and_then(|snapshot| snapshot.sections.get(*id))
                    .unwrap_or_else(|| unreachable!("snapshot reuse requires a known previous snapshot"));
                sections.insert((*id).to_string(), Arc::clone(accepted));
                continue;
            }
            let snapshot = if snapshot_advanced {
                match prepared_snapshot {
                    PreparedSnapshot::Typed(snapshot) => snapshot,
                    PreparedSnapshot::ReusePrevious => unreachable!(),
                }
            } else {
                rejected_snapshot.cloned()
            };
            if let Some(mut snapshot) = snapshot {
                if section.records_delivery()
                    && let Some(object) = snapshot.as_object_mut()
                {
                    let digest = delivered_digest.map(Value::String).or_else(|| {
                        rejected_snapshot
                            .and_then(|old| old.get("_retained_delivery"))
                            .cloned()
                    });
                    if let Some(digest) = digest {
                        object.insert("_retained_delivery".to_string(), digest);
                    }
                }
                sections.insert((*id).to_string(), Arc::new(snapshot));
            }
        }

        WorldStateSnapshot { sections }
    }
}

fn render_world_state_candidate(
    fragment: &dyn ContextualUserFragment,
    max_bytes: usize,
) -> Option<String> {
    if max_bytes == usize::MAX {
        return Some(fragment.render());
    }
    let (open, close) = fragment.markers();
    let overhead = open.len() + close.len();
    let body = fragment.body_if_fits(max_bytes.checked_sub(overhead)?)?;
    Some(format!("{open}{body}{close}"))
}

pub use environment::{EnvironmentState, EnvironmentStatus};
