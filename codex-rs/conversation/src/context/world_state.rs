//! WorldState: registration of sections plus the budgeted rendering pass.

mod agents_md;
mod apps_instructions;
mod environment;
mod environment_time;
mod extensions;
mod merge_patch;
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
pub use plugins_instructions::PluginsInstructionsState;
pub use subagents::SubagentsState;
pub use task_state::TaskState;

use extensions::WorldStateContextFragment;
use extensions::extension_source_annotation;
use extensions::removed_extension_fragment;
use crate::context::ContextualUserFragment;
use codex_context_fragments::ModelContextBudget;
use codex_context_fragments::RenderedContextFragment;
use codex_protocol::models::ResponseItem;
use indexmap::IndexMap;
use serde_json::Map;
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
        self.add_unique_section(S::ID, section);
    }

    fn add_unique_section(&mut self, id: &'static str, section: impl ErasedWorldStateSection + 'static) {
        assert!(
            !self.sections.contains_key(id),
            "duplicate world-state section ID: {id}"
        );
        self.sections.insert(id, std::sync::Arc::new(section));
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
        let mut extension_renderings = Map::new();
        let mut ordered = self.sections.iter().collect::<Vec<_>>();
        ordered.sort_by_key(|(_, section)| !section.required());
        for (id, section) in ordered {
            let _render_span =
                tracing::trace_span!(target: "codex_core::context::world_state", "world_state.render_section", section_id = *id).entered();
            let SectionRender {
                previous,
                snapshot: prepared_snapshot,
                fragments: mut delivery,
            } = section.render_fragments(history(id));
            let rejected_snapshot = match &previous {
                PreviousSectionState::Known(previous) => Some(*previous),
                PreviousSectionState::Absent | PreviousSectionState::Unknown => None,
            };
            let mut accepted_rendering = previous_snapshot
                .and_then(|snapshot| snapshot.rendered_extension(id))
                .cloned()
                .or_else(|| section.retained_rendering());
            let previously_observed = !matches!(&previous, PreviousSectionState::Absent)
                || accepted_rendering.is_some();
            let labeled = section.labels_extension_delivery() && !delivery.is_empty();
            let annotation = labeled.then(|| extension_source_annotation(id));
            let mut fallback_snapshot = None;
            let mut required = section.required();
            let mut rendered = Vec::with_capacity(delivery.len());
            let mut candidate_budget = budget.clone();
            let mut fits = true;
            for fragment in &delivery {
                let allowance = if required { usize::MAX } else { candidate_budget.remaining_bytes() };
                let Some(text) = render_world_state_candidate(fragment.as_ref(), annotation.as_deref(), allowance) else {
                    fits = false;
                    break;
                };
                fits &= candidate_budget.try_take(&text);
                rendered.push(text);
            }
            if !fits
                && !required
                && previously_observed
                && delivery
                    .iter()
                    .all(|fragment| matches!(fragment.role(), "developer" | "user"))
                && let Some((snapshot, fragment)) = section.budget_fallback()
                && !snapshot.is_null()
                && matches!(fragment.role(), "developer" | "user")
                && let Some(text) = render_world_state_candidate(fragment.as_ref(), annotation.as_deref(), 1024)
            {
                // Only this bounded invalidation may overflow the optional allowance.
                // Never advance to the full catalog's snapshot on fallback delivery.
                let already_delivered = rejected_snapshot == Some(&snapshot)
                    && accepted_rendering.as_ref().is_some_and(|old| {
                        old["role"] == fragment.role() && old["text"] == text.as_str()
                    });
                fallback_snapshot = Some(snapshot);
                delivery = if already_delivered {
                    Vec::new()
                } else {
                    vec![fragment]
                };
                rendered = if already_delivered {
                    Vec::new()
                } else {
                    vec![text]
                };
                required = true;
                candidate_budget = budget.clone();
                fits = rendered.iter().all(|text| candidate_budget.try_take(text));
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
                    if section.retains_rendered_fragment()
                        && delivery.iter().any(|fragment| fragment.role() == "user")
                        && let Some(previous) = accepted_rendering.as_ref()
                            .filter(|rendering| rendering["role"] == "developer")
                        && let Some(withdrawal) = removed_extension_fragment(id, previous)
                    {
                        // Like explicit source removal, revoking prior policy is
                        // required control context, not an optional catalog excerpt.
                        let withdrawal = WorldStateContextFragment(withdrawal);
                        let rendered = withdrawal.render();
                        if !budget.try_take(&rendered) {
                            // Required revocation stays whole, but its overflow
                            // must not leave allowance for later optional sections.
                            budget = ModelContextBudget::new(0);
                        }
                        emit(
                            id,
                            Box::new(RenderedContextFragment::new(withdrawal.role(), rendered)),
                        );
                    }
                    for (fragment, rendered) in delivery.into_iter().zip(rendered) {
                        if section.records_delivery() {
                            delivered_digest = Some(delivery_digest(&rendered));
                        }
                        let role = fragment.role();
                        if section.retains_rendered_fragment()
                            && !accepted_rendering.as_ref().is_some_and(|old| {
                                old["role"] == role && old["text"] == rendered.as_str()
                            })
                        {
                            accepted_rendering = Some(if labeled {
                                serde_json::json!({"role": role, "text": rendered, "source_labeled": true})
                            } else {
                                serde_json::json!({"role": role, "text": rendered})
                            });
                        }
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
                fallback_snapshot.or_else(|| match prepared_snapshot {
                    PreparedSnapshot::Typed(snapshot) => snapshot,
                    PreparedSnapshot::Deferred => section.snapshot(),
                    PreparedSnapshot::ReusePrevious => unreachable!(),
                })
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
                if section.retains_rendered_fragment()
                    && let Some(rendering) = accepted_rendering
                {
                    extension_renderings.insert((*id).to_string(), rendering);
                }
            }
        }

        if !extension_renderings.is_empty() {
            sections.insert(
                "_codex_extension_delivery".to_string(),
                Arc::new(Value::Object(extension_renderings)),
            );
        }

        WorldStateSnapshot { sections }
    }
}

fn render_world_state_candidate(
    fragment: &dyn ContextualUserFragment,
    annotation: Option<&str>,
    max_bytes: usize,
) -> Option<String> {
    let annotation = annotation.unwrap_or_default();
    if annotation.is_empty() && max_bytes == usize::MAX {
        return Some(fragment.render());
    }
    let (open, close) = fragment.markers();
    let overhead = open.len() + annotation.len() + close.len();
    let body = fragment.body_if_fits(max_bytes.checked_sub(overhead)?)?;
    Some(format!("{open}{annotation}{body}{close}"))
}

pub use environment::{EnvironmentState, EnvironmentStatus};
