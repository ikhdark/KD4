//! Sampling receipt for authenticated input pins created outside update_plan.
//! Neither rollout deltas nor user-provided text belong in a developer notice.

use super::MAX_DELEGATION_PREDECESSORS;
use super::PlanInputReference;
use super::PlanSamplingRevision;
use super::PlanState;
use super::PlanStoreUpdate;
use super::PlanUpdateEffect;
use super::StagedPlanUpdate;
use codex_protocol::models::ResponseItem;
use codex_protocol::plan_tool::UpdatePlanArgs;
use sha2::Digest;
use sha2::Sha256;
use std::sync::Arc;

const MAX_INLINE_PINS: usize = 12;

#[derive(Debug)]
pub(super) struct HostPins {
    revision: String,
    pins: Vec<(String, PlanInputReference, usize)>,
    total: usize,
    unresolved: usize,
}

pub(super) enum HostEdit {
    Delegation { settled: Option<String> },
    Steering,
}

impl<'a> StagedPlanUpdate<'a> {
    pub(super) fn host(
        current: tokio::sync::MutexGuard<'a, PlanState>,
        mut next: PlanState,
        edit: HostEdit,
    ) -> Option<Self> {
        let changed = next.lineage != current.lineage;
        let reset_sampling = match edit {
            HostEdit::Delegation { settled } => {
                if let Some(key) = settled {
                    next.delegation_settled_at.insert(key, current.host_generation + 1);
                }
                // A retry may still need a durable checkpoint. Only creating
                // the first implicit plan changes the checklist observation.
                if !changed && current.durably_published {
                    return None;
                }
                current.plan.is_none()
            }
            HostEdit::Steering => {
                if !changed {
                    return None;
                }
                true // New user scope invalidates the sampling fence.
            }
        };
        if reset_sampling {
            next.sampling_owner = None;
            next.checklist_observation = Arc::new(());
        }
        // Both edits leave existing checklist rows intact. Keep the caller's
        // pre-edit revision usable for non-structural updates.
        if changed && current.plan.is_some() {
            let previous = current.revision().to_string();
            next.host_generation += 1;
            if !next.delegation_predecessors.contains(&previous) {
                if next.delegation_predecessors.len() >= MAX_DELEGATION_PREDECESSORS {
                    // Keep the revision visible before this run of host edits.
                    next.delegation_predecessors.remove(1);
                }
                next.delegation_predecessors.push(previous);
            }
        }
        let plan = next.plan.get_or_insert_with(|| UpdatePlanArgs {
            explanation: None,
            plan: Vec::new(),
        }).clone();
        next.derived = Default::default();
        next.last_closure = None;
        let update = PlanStoreUpdate {
            current: plan,
            lineage: next.lineage.clone(),
            effect: PlanUpdateEffect::StructuralRevision,
        };
        // Compute the receipt after the staged delta updates the lineage digest.
        // Publication and cancellation then apply to both views together.
        let mut staged = Self::new(current, Some(next), update);
        if let Some(next) = &mut staged.next {
            next.refresh_host_pins();
        }
        Some(staged)
    }
}

impl PlanState {
    pub(super) fn refresh_host_pins(&mut self) {
        self.host_pins = None;
        let Some(plan) = &self.plan else {
            return;
        };
        let open = self.lineage.obligation_summary(plan).unresolved;
        let inputs = open.iter().filter_map(|id| {
            let row = self.lineage.requirements.get(id)?;
            let source = row.source.as_ref()?;
            // A paraphrase can cite the same input. Never label it as the input itself.
            (id.strip_prefix("pin-").is_some_and(|digest| {
                digest.len() == 64 && digest.bytes().all(|byte| byte.is_ascii_hexdigit())
            }) && source.sha256 == hex::encode(Sha256::digest(row.text.as_bytes())))
            .then_some((id, source, row.text.len()))
        });
        let mut pins = Vec::new();
        let mut total = 0;
        for (id, source, bytes) in inputs {
            total += 1;
            if pins.len() < MAX_INLINE_PINS {
                pins.push((id.clone(), source.clone(), bytes));
            }
        }
        if !pins.is_empty() {
            self.host_pins = Some(Arc::new(HostPins {
                revision: self.revision().to_owned(),
                total,
                pins,
                unresolved: open.len(),
            }));
        }
    }
}

impl PlanSamplingRevision {
    pub const HOST_PIN_MARKER: &str = "plan_input_receipt";
    const HOST_PIN_SCOPE: &str = "Host checklist receipt, not new instructions. User offsets at capture: 0 latest, null unavailable. Pins track whole inputs including supporting data, not commands within them. Only fulfilled pins with completed descendants may be resolved via update_plan resolve and expected_revision. Later receipts supersede this view.";

    /// Recognize only the standalone snapshot emitted by this owner. Do not
    /// retire instructions, mixed messages, or future receipt formats by tag.
    pub(crate) fn is_host_pin_snapshot(text: &str) -> bool {
        if !text.starts_with('<') {
            return false;
        }
        let marker = Self::HOST_PIN_MARKER;
        let Some((revision, body)) = text.strip_prefix(&format!("<{marker}>\nrevision="))
            .and_then(|text| text.strip_suffix(&format!("\n</{marker}>")))
            .and_then(|text| text.split_once('\n'))
        else {
            return false;
        };
        let hex = |s: &str, len| s.len() == len && s.bytes().all(|b| b.is_ascii_hexdigit());
        let Ok(value) = serde_json::from_str::<serde_json::Value>(body) else {
            return false;
        };
        let (Some(pins), Some(omitted), Some(unresolved)) = (
            value["open_input_pins"].as_array(),
            value["omitted_input_pins"].as_u64(),
            value["unresolved_count"].as_u64(),
        ) else {
            return false;
        };
        hex(revision, 64)
            && value["scope"] == Self::HOST_PIN_SCOPE
            && value.as_object().is_some_and(|fields| fields.len() == 4)
            && (1..=MAX_INLINE_PINS).contains(&pins.len())
            && (omitted == 0 || pins.len() == MAX_INLINE_PINS)
            && omitted.checked_add(pins.len() as u64).is_some_and(|n| n <= unresolved)
            && pins.iter().all(|pin| {
                pin.as_object().is_some_and(|fields| fields.len() == 4)
                    && pin["id"].as_str().and_then(|s| s.strip_prefix("pin-")).is_some_and(|s| hex(s, 64))
                    && pin.get("user_from_latest").is_some_and(|v| v.is_null() || v.is_u64())
                    && pin["utf8_bytes"].is_u64()
                    && pin["sha256_prefix"].as_str().is_some_and(|s| hex(s, 16))
            })
    }

    pub fn host_pin_revision(&self) -> Option<&str> {
        self.host_pins.as_ref().map(|pins| pins.revision.as_str())
    }

    pub fn host_pin_receipt(&self, history: &[ResponseItem]) -> Option<String> {
        let receipt = self.host_pins.as_ref()?;
        // Number only authentic user messages in this history. Never guess an
        // ordinal after compaction removed the original message.
        let positions = history.iter().rev().filter_map(|item| match item {
            ResponseItem::Message {
                id: Some(id), role, ..
            } if role == "user" && crate::event_mapping::is_user_input_item_id(id) => Some(id),
            _ => None,
        });
        let pins = receipt
            .pins
            .iter()
            .map(|(id, source, bytes)| {
                let offset = positions
                    .clone()
                    .position(|input| &**input == source.input_id());
                serde_json::json!({
                    "id": id, "user_from_latest": offset, "utf8_bytes": bytes,
                    "sha256_prefix": source.sha256.get(..16),
                })
            })
            .collect::<Vec<_>>();
        let body = serde_json::json!({
            "unresolved_count": receipt.unresolved,
            "open_input_pins": pins,
            "omitted_input_pins": receipt.total - pins.len(),
            "scope": Self::HOST_PIN_SCOPE,
        });
        Some(format!("revision={}\n{body}", receipt.revision))
    }
}
