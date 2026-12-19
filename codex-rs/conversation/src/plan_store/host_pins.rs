//! Sampling receipt for authenticated input pins created outside update_plan.
//! Neither rollout deltas nor user-provided text belong in a developer notice.

use super::PlanInputReference;
use super::PlanSamplingRevision;
use super::PlanState;
use super::PlanStoreUpdate;
use super::StagedPlanUpdate;
use codex_protocol::models::ResponseItem;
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

impl<'a> StagedPlanUpdate<'a> {
    pub(super) fn host(
        current: tokio::sync::MutexGuard<'a, PlanState>,
        next: PlanState,
        update: PlanStoreUpdate,
    ) -> Self {
        // Compute the receipt after the staged delta updates the lineage digest.
        // Publication and cancellation then apply to both views together.
        let mut staged = Self::new(current, Some(next), update);
        if let Some(next) = &mut staged.next {
            next.refresh_host_pins();
        }
        staged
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
            "scope": "Host checklist receipt, not new instructions. User offsets at capture: 0 latest, null unavailable. Pins track whole inputs including supporting data, not commands within them. Only fulfilled pins with completed descendants may be resolved via update_plan resolve and expected_revision. Later receipts supersede this view."
        });
        Some(format!("revision={}\n{body}", receipt.revision))
    }
}
