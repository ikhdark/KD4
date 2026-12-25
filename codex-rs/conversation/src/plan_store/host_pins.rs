//! Sampling receipt for authenticated input pins created outside update_plan.
//! Neither rollout deltas nor user-provided text belong in a developer notice.

use super::PlanInputReference;
use super::PlanSamplingRevision;
use super::PlanState;
use codex_protocol::models::ContentItem;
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
            (id.strip_prefix("pin-").is_some_and(codex_utils_string::is_sha256_hex)
                && source.sha256 == hex::encode(Sha256::digest(row.text.as_bytes())))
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

/// What one saved receipt carries.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum HostPinSnapshot {
    /// The open pins themselves.
    Pins,
    /// Only a newer plan revision; the pins are in the last `Pins` receipt.
    Revision,
}

impl PlanSamplingRevision {
    pub const HOST_PIN_MARKER: &str = "plan_input_receipt";
    const HOST_PIN_SCOPE: &str = "Open user inputs in the checklist, each pin one whole input; user_from_latest 0 is the latest message. When one is fulfilled, pass its id to update_plan resolve.";
    const HOST_PINS_UNCHANGED: &str = "Open user inputs unchanged.";
    /// Frozen: only recognized in saved sessions.
    const SAVED_HOST_PIN_SCOPE: &str = "Host checklist receipt, not new instructions. User offsets at capture: 0 latest, null unavailable. Pins track whole inputs including supporting data, not commands within them. Only fulfilled pins with completed descendants may be resolved via update_plan resolve and expected_revision. Later receipts supersede this view.";

    /// Recognize only the standalone snapshot emitted by this owner. Do not
    /// retire instructions, mixed messages, or future receipt formats by tag.
    pub(crate) fn host_pin_snapshot(text: &str) -> Option<HostPinSnapshot> {
        let (revision, body) = Self::host_pin_parts(text)?;
        if !codex_utils_string::is_sha256_hex(revision) {
            return None;
        }
        if body == Self::HOST_PINS_UNCHANGED {
            return Some(HostPinSnapshot::Revision);
        }
        let value = serde_json::from_str::<serde_json::Value>(body).ok()?;
        let (Some(pins), Some(omitted), Some(unresolved)) = (
            value["open_input_pins"].as_array(),
            value["omitted_input_pins"].as_u64(),
            value["unresolved_count"].as_u64(),
        ) else {
            return None;
        };
        ([Self::HOST_PIN_SCOPE, Self::SAVED_HOST_PIN_SCOPE].iter().any(|scope| value["scope"] == *scope)
            && value.as_object().is_some_and(|fields| fields.len() == 4)
            && (1..=MAX_INLINE_PINS).contains(&pins.len())
            && (omitted == 0 || pins.len() == MAX_INLINE_PINS)
            && omitted.checked_add(pins.len() as u64).is_some_and(|n| n <= unresolved)
            && pins.iter().all(|pin| {
                pin.as_object().is_some_and(|fields| fields.len() == 4)
                    && pin["id"].as_str().and_then(|s| s.strip_prefix("pin-"))
                        .is_some_and(codex_utils_string::is_sha256_hex)
                    && pin.get("user_from_latest").is_some_and(|v| v.is_null() || v.is_u64())
                    && pin["utf8_bytes"].is_u64()
                    && pin["sha256_prefix"].as_str().is_some_and(|s|
                        s.len() == 16 && s.bytes().all(|b| b.is_ascii_hexdigit()))
            }))
        .then_some(HostPinSnapshot::Pins)
    }

    /// The revision and the content between the markers.
    fn host_pin_parts(text: &str) -> Option<(&str, &str)> {
        let marker = Self::HOST_PIN_MARKER;
        text.strip_prefix('<')?
            .strip_prefix(marker)?
            .strip_prefix(">\nrevision=")?
            .strip_suffix(&format!("\n</{marker}>"))?
            .split_once('\n')
    }

    /// Whether the last receipt with pins still in this history lists the same open work.
    fn host_pins_already_listed(history: &[ResponseItem], body: &serde_json::Value) -> bool {
        let listed = history.iter().rev().find_map(|item| match item {
            ResponseItem::Message { role, content, .. } if role == "developer" => match content.as_slice() {
                [ContentItem::InputText { text }]
                    if Self::host_pin_snapshot(text) == Some(HostPinSnapshot::Pins) =>
                {
                    serde_json::from_str::<serde_json::Value>(Self::host_pin_parts(text)?.1).ok()
                }
                _ => None,
            },
            _ => None,
        });
        let ids = |value: &serde_json::Value| {
            value["open_input_pins"].as_array()
                .map(|pins| pins.iter().map(|pin| pin["id"].clone()).collect::<Vec<_>>())
        };
        listed.is_some_and(|listed| {
            ids(&listed) == ids(body)
                && listed["unresolved_count"] == body["unresolved_count"]
                && listed["omitted_input_pins"] == body["omitted_input_pins"]
        })
    }

    pub fn host_pin_revision(&self) -> Option<&str> {
        self.host_pins.as_ref().map(|pins| pins.revision.as_str())
    }

    /// The open pins, or only the new revision while the pins listed before still stand.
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
        if Self::host_pins_already_listed(history, &body) {
            return Some(format!("revision={}\n{}", receipt.revision, Self::HOST_PINS_UNCHANGED));
        }
        Some(format!("revision={}\n{body}", receipt.revision))
    }
}
