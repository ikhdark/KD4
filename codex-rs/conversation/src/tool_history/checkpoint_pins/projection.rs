//! Apply checkpoint pins and extend the projection actually sent to the provider.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::ops::Deref;
use std::sync::Arc;

use codex_protocol::models::ResponseItem;

use super::FailureResolutionIndex;
use super::checkpoint_argument;
use super::qualify_stale_pin;
use super::tool_argument_text;

use crate::tool_history::RetiredFailurePin;
use crate::tool_history::ToolHistoryState;
use crate::tool_history::canonical_textual_output_identity;
use crate::tool_history::has_non_text_output;
use crate::tool_history::output_call_id;
use crate::tool_history::phase_checkpoint::PRESSURE_RETIREMENT_SOURCE;
use crate::tool_history::phase_checkpoint::phase_checkpoint_payload;
use crate::tool_history::phase_checkpoint_ids;
use crate::tool_history::receipts::ToolHistoryReceipt;
use crate::tool_history::replace_model_visible_output_text;
use crate::tool_history::sha256;
use crate::tool_history::textual_output_body_mut;
use crate::tool_history::textual_output_identity;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ToolHistorySubstitution {
    pub item_index: usize,
    pub call_id: String,
    pub bounded_output_sha256: String,
    pub receipt_id: String,
    pub substituted_output_sha256: String,
}

/// The projection sent in the previous sampling request, keyed by the prepared
/// (pre-projection) items it was computed from. Later requests, including a new
/// user turn's, extend it instead of recomputing it; see
/// [`ToolHistoryState::project_continuation`].
#[derive(Clone, Debug)]
pub struct SamplingProjectionAnchor {
    pub prepared_items: Arc<[ResponseItem]>,
    pub projection: ToolHistoryProjection,
}

#[derive(Clone, Debug, Default)]
pub struct ToolHistoryProjection {
    pub items: Arc<[ResponseItem]>,
    pub unreplaced_items: Arc<[ResponseItem]>,
    pub substitutions: Arc<[ToolHistorySubstitution]>,
}

#[derive(Clone, Debug)]
enum ProjectedResponseItems {
    Shared(Arc<[ResponseItem]>),
    Owned(Vec<ResponseItem>),
}

impl ProjectedResponseItems {
    fn make_owned(&mut self) -> &mut Vec<ResponseItem> {
        if let Self::Shared(items) = self {
            *self = Self::Owned(items.to_vec());
        }
        match self {
            Self::Shared(_) => unreachable!("shared projection should have been materialized"),
            Self::Owned(items) => items,
        }
    }

    fn into_shared(self) -> Arc<[ResponseItem]> {
        match self {
            Self::Shared(items) => items,
            Self::Owned(items) => items.into(),
        }
    }
}

impl Deref for ProjectedResponseItems {
    type Target = [ResponseItem];

    fn deref(&self) -> &Self::Target {
        match self {
            Self::Shared(items) => items,
            Self::Owned(items) => items,
        }
    }
}

impl ToolHistoryState {
    pub fn has_phase_checkpoint(items: &[ResponseItem]) -> bool {
        items
            .iter()
            .any(|item| phase_checkpoint_ids(item).is_some())
    }

    /// Identify first-time checkpoint replacements from the provider-bound
    /// input, not from a projection that was merely prepared.
    pub(crate) fn delivered_retired_failure_pins(
        &self,
        delivered: &[ResponseItem],
        provider_history: &[ResponseItem],
        canonical: &[ResponseItem],
    ) -> BTreeMap<String, RetiredFailurePin> {
        let mut bindings = None;
        let mut result = BTreeMap::new();
        for (call_id, output) in delivered.iter().filter_map(canonical_textual_output_identity) {
            let Some(candidate) = self.candidates.get(call_id) else { continue };
            if candidate.successful
                || self.retired_failure_pins.get(call_id).is_some_and(|pin| pin.matches(candidate))
                || !output.starts_with('{')
                || output == candidate.bounded_model_output.as_str()
            {
                continue;
            }
            let Some(pins) = self.checkpoint_pins(candidate) else { continue };
            // Freshness may have changed since dispatch. Match the exact
            // delivered variant, not the one a new projection would choose.
            if ![
                Some(&pins.base),
                pins.enriched.as_ref(),
                pins.qualified.as_ref(),
                Some(&pins.stale_base),
                pins.stale_enriched.as_ref(),
                pins.stale_qualified.as_ref(),
            ]
            .into_iter()
            .flatten()
            .any(|pin| output == pin.text.as_str())
            {
                continue;
            }
            let (retired, reused, raw_pairs, provider_pairs) = bindings.get_or_insert_with(|| {
                (
                    canonical.iter().filter_map(phase_checkpoint_ids).flatten().collect::<BTreeSet<_>>(),
                    crate::tool_occurrence::reused_call_ids(canonical),
                    crate::tool_occurrence::pairs(canonical),
                    crate::tool_occurrence::pairs(provider_history),
                )
            });
            if !retired.contains(call_id) || reused.contains(call_id) {
                continue;
            }
            let raw_index = canonical.iter().position(|item| {
                output_call_id(item) == Some(call_id) && !has_non_text_output(item)
                    && canonical_textual_output_identity(item).is_some_and(|(_, raw)| {
                        sha256(raw.as_bytes()) == candidate.derived.bounded_model_output_sha256
                    })
            });
            let provider_index = provider_history.iter().position(|item| {
                canonical_textual_output_identity(item).is_some_and(|(id, text)| {
                    id == call_id && text == output && !has_non_text_output(item)
                })
            });
            let (Some(raw_index), Some(provider_index)) = (raw_index, provider_index) else { continue };
            let argument_stub = raw_pairs[raw_index]
                .zip(provider_pairs[provider_index])
                .and_then(|(raw, sent)| {
                    let argument = checkpoint_argument(raw, &canonical[raw])?;
                    tool_argument_text(&provider_history[sent])
                        .filter(|text| *text == argument.stub.as_str())?;
                    Some(argument.stub)
                });
            result.insert(call_id.to_owned(), RetiredFailurePin {
                raw_sha256: candidate.derived.bounded_model_output_sha256.clone(),
                artifact_id: candidate.artifact_id.clone(),
                artifact_sha256: candidate.artifact_sha256.clone(),
                artifact_bytes: candidate.artifact_bytes,
                output: output.into_owned(),
                argument_stub,
            });
        }
        result
    }

    pub(crate) fn record_retired_failure_pins(
        &mut self,
        pins: &BTreeMap<String, RetiredFailurePin>,
    ) -> bool {
        let mut changed = false;
        for (call, pin) in pins {
            if self.candidates.get(call).is_some_and(|candidate| pin.matches(candidate))
                && !self.retired_failure_pins.get(call).is_some_and(|saved| {
                    self.candidates.get(call).is_some_and(|candidate| saved.matches(candidate))
                })
            {
                self.retired_failure_pins.insert(call.clone(), pin.clone());
                changed = true;
            }
        }
        changed
    }

    /// Sampling retains the working set across user turns. A final answer is
    /// not a checkpoint: a follow-up may make the same evidence actionable.
    /// Phase checkpoints (explicit or context-pressure) and budgeted
    /// compaction remain retirement owners.
    pub fn project_sampling(&self, items: Arc<[ResponseItem]>) -> ToolHistoryProjection {
        let checkpointed = self.apply_checkpoint_pins(&items);
        ToolHistoryProjection {
            items: Arc::clone(&checkpointed),
            unreplaced_items: checkpointed,
            ..Default::default()
        }
    }

    /// Replace outputs retired by phase checkpoints with their recovery pins.
    /// Sampling and its token estimate share this, so the estimate that drives
    /// automatic compaction sees the prompt sampling will actually send.
    pub fn apply_checkpoint_pins(&self, items: &Arc<[ResponseItem]>) -> Arc<[ResponseItem]> {
        // Explicit phase checkpoints can also retire current-task evidence.
        let mut retired = BTreeSet::new();
        let mut pressure_cleanup = false;
        for item in items.iter() {
            if let Some(payload) = phase_checkpoint_payload(item) {
                pressure_cleanup |= payload["source"] == PRESSURE_RETIREMENT_SOURCE;
                if let Some(receipts) = payload["receipts"].as_object() {
                    retired.extend(receipts.keys().cloned());
                }
            }
        }
        if retired.is_empty() {
            return if pressure_cleanup {
                items.iter().filter(|item| !phase_checkpoint_payload(item)
                    .is_some_and(|payload| payload["source"] == PRESSURE_RETIREMENT_SOURCE))
                    .cloned().collect::<Vec<_>>().into()
            } else {
                Arc::clone(items)
            };
        }
        let reused = crate::tool_occurrence::reused_call_ids(items);
        let mut checkpointed = ProjectedResponseItems::Shared(Arc::clone(items));
        let pairs = crate::tool_occurrence::pairs(items);
        let resolutions = FailureResolutionIndex::default();
        for (index, item) in items.iter().enumerate() {
            let Some((call_id, output)) = canonical_textual_output_identity(item) else {
                continue;
            };
            if reused.contains(call_id)
                || !retired.contains(call_id)
                || has_non_text_output(item)
            {
                continue;
            }
            let Some(candidate) = self.candidates.get(call_id) else {
                continue;
            };
            if candidate.consumed_by_generation.is_none()
                || sha256(output.as_bytes()) != candidate.derived.bounded_model_output_sha256
            {
                continue;
            }
            let call = pairs[index].map(|call| (call, &items[call]));
            let (pin_text, argument) = if let Some(pin) = self.retired_failure_pins.get(call_id)
                .filter(|pin| pin.matches(candidate))
            {
                let argument = pin.argument_stub.as_ref().and_then(|stub| {
                    let (index, item) = call?;
                    checkpoint_argument(index, item).filter(|argument| &argument.stub == stub)
                });
                (&pin.output, argument)
            } else {
                if !candidate.successful && self.failure_resolution(candidate, &resolutions).is_none() {
                    continue;
                }
                let Some(rewrite) = self.checkpoint_rewrite(candidate, call) else { continue };
                (&rewrite.pin.text, rewrite.argument)
            };
            let pin_text = if self.artifact_pin_source_invalidated(candidate) {
                qualify_stale_pin(pin_text).unwrap_or_else(|| pin_text.clone())
            } else {
                pin_text.clone()
            };
            let updated = checkpointed.make_owned();
            if let Some((_, body)) = textual_output_body_mut(&mut updated[index]) {
                replace_model_visible_output_text(body, pin_text);
                if let Some(argument) = argument {
                    match &mut updated[argument.index] {
                        ResponseItem::FunctionCall { arguments, .. } => *arguments = argument.stub,
                        ResponseItem::CustomToolCall { input, .. } => *input = argument.stub,
                        _ => unreachable!("checkpoint argument was derived from this call"),
                    }
                }
            }
        }
        // Recovery pins carry the needed addresses. Runtime retirement records
        // remain in canonical history, not in every subsequent model request.
        if pressure_cleanup {
            checkpointed.make_owned().retain(|item| {
                !phase_checkpoint_payload(item)
                    .is_some_and(|payload| payload["source"] == PRESSURE_RETIREMENT_SOURCE)
            });
        }
        checkpointed.into_shared()
    }



    /// Extend the projection sent in the previous sampling request by the items
    /// prepared since, instead of re-running the budget over items the model
    /// already received.
    ///
    /// Consumption marks change after every generation, so a fresh budget pass
    /// rewrote or dropped earlier outputs on nearly every continuation request.
    /// Each rewrite moved the provider's prompt-prefix cache boundary back to
    /// that item, and evicting evidence the model had just read made it re-read
    /// the same files. Earlier items, across user turns too, therefore keep
    /// exactly the representation they were sent with. Recompute the full
    /// projection only if the anchor no longer matches or a checkpoint follows.
    pub fn project_continuation(
        &self,
        anchor: &SamplingProjectionAnchor,
        prepared_items: Arc<[ResponseItem]>,
    ) -> Option<ToolHistoryProjection> {
        let anchored_len = anchor.prepared_items.len();
        if !Arc::ptr_eq(&prepared_items, &anchor.prepared_items)
            && (prepared_items.len() < anchored_len
                || prepared_items[..anchored_len] != anchor.prepared_items[..])
        {
            return None;
        }
        let tail = &prepared_items[anchored_len..];
        // Agent messages and real user requests both continue the earlier
        // layout, so the provider's cached prefix survives a new user turn.
        if Self::has_phase_checkpoint(tail) {
            return None;
        }
        let extend = |base: &Arc<[ResponseItem]>| -> Arc<[ResponseItem]> {
            if Arc::ptr_eq(base, &anchor.prepared_items) {
                // The prepared input already contains the unchanged prefix and tail.
                Arc::clone(&prepared_items)
            } else if tail.is_empty() {
                Arc::clone(base)
            } else {
                let mut items = Vec::with_capacity(base.len().saturating_add(tail.len()));
                items.extend(base.iter().cloned());
                items.extend(tail.iter().cloned());
                items.into()
            }
        };
        let items = extend(&anchor.projection.items);
        let unreplaced_items = if Arc::ptr_eq(
            &anchor.projection.unreplaced_items,
            &anchor.projection.items,
        ) {
            Arc::clone(&items)
        } else {
            extend(&anchor.projection.unreplaced_items)
        };
        // The anchored receipts and their indices are unchanged.
        Some(ToolHistoryProjection {
            items,
            unreplaced_items,
            substitutions: Arc::clone(&anchor.projection.substitutions),
        })
    }
}

pub fn substitutions_overlap_items<'a>(
    substitutions: &[ToolHistorySubstitution],
    mut item_at: impl FnMut(usize) -> Option<&'a ResponseItem>,
) -> bool {
    substitutions.iter().any(|substitution| {
        item_at(substitution.item_index)
            .and_then(textual_output_identity)
            .is_some_and(|(call_id, text)| {
                call_id == substitution.call_id
                    && sha256(text.as_bytes()) == substitution.bounded_output_sha256
            })
    })
}

pub fn substitutions_match_items<'a>(
    substitutions: &[ToolHistorySubstitution],
    mut item_at: impl FnMut(usize) -> Option<&'a ResponseItem>,
) -> bool {
    substitutions.iter().all(|substitution| {
        item_at(substitution.item_index)
            .and_then(textual_output_identity)
            .is_some_and(|(call_id, text)| {
                let receipt_id_matches = serde_json::from_str::<ToolHistoryReceipt>(text)
                    .is_ok_and(|receipt| receipt.receipt_id() == substitution.receipt_id);
                call_id == substitution.call_id
                    && sha256(text.as_bytes()) == substitution.substituted_output_sha256
                    && receipt_id_matches
            })
    })
}
