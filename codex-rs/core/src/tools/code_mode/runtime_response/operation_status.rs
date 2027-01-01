//! Records publication facts before nested evidence can spill or be projected.

use codex_code_mode::PatchOutcome;
use codex_protocol::plan_tool::PlanUpdateEffect;
use codex_protocol::tool_failure::ToolEffectsState;
use codex_protocol::tool_failure::ToolExecutionState;
use codex_tools::builtin_specs::UPDATE_PLAN_TOOL_NAME;
use serde_json::Value;
use serde_json::json;

use crate::tools::code_mode::packet::CodeModePacketReceipt;
use crate::tools::code_mode::receipt_status::receipt_status;
use crate::tools::context::HandlerDisposition;
use crate::tools::context::ToolDispatchState;

#[derive(Clone, Copy, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
enum Publication {
    Committed,
    Observed,
    NoEffect,
    Historical,
    Unknown,
}

#[derive(serde::Serialize)]
#[serde(rename_all = "snake_case")]
enum Next {
    UseRecordedRevision,
    VerifyManifest,
    ReconcileUnfinishedWork,
    InspectOwner,
}

/// Only the registered native owner may supply these facts. A script error,
/// a display excerpt or a result from another tool cannot attest publication.
pub(in crate::tools::code_mode) struct Operation(Option<Value>);

impl Operation {
    pub(in crate::tools::code_mode) fn capture(
        native: Option<&str>,
        dispatch: &ToolDispatchState,
        result: &Value,
        failed: bool,
    ) -> Self {
        let Some(name @ (UPDATE_PLAN_TOOL_NAME | "apply_patch")) = native else {
            return Self(None);
        };
        let failure = &result["tool_failure"];
        let effects = receipt_status::<ToolEffectsState>(&failure["effects"]);
        let execution = receipt_status::<ToolExecutionState>(&failure["execution_state"])
            .unwrap_or(if failed { ToolExecutionState::Unknown } else { ToolExecutionState::Completed });
        let mut row = json!({"execution_state": execution});
        let mut publication = Publication::Unknown;
        // A cancelled wait can carry a completed publication. Never lift
        // through a hook or a cleanup uncertainty overriding the settlement.
        let handler = &failure["details"]["handler_settlement"];
        let reported = dispatch.is_aborted() && effects == Some(ToolEffectsState::Reported);
        let receipt = if reported { &handler["result"] } else { result };
        let patch_id = receipt["operation_id"].as_str().filter(|_| name == "apply_patch");
        if let Some(id) = patch_id {
            row["operation_id"] = id.into();
        }
        if patch_id.is_some() && receipt["historical_receipt"] == true {
            // Recovery can return an earlier failure too. Even its no-effect
            // receipt is historical, not a new assessment of the endpoints.
            publication = Publication::Historical;
        } else if effects == Some(ToolEffectsState::None)
            && execution != ToolExecutionState::Unknown
            && failure["live_operations"].as_array().is_some_and(Vec::is_empty)
        {
            publication = Publication::NoEffect;
        } else if name == UPDATE_PLAN_TOOL_NAME {
            if (!failed || (reported && handler["disposition"] == json!(HandlerDisposition::SettledSuccess)))
                && receipt["current_plan"].is_object()
                && let Some(effect) = receipt_status::<PlanUpdateEffect>(&receipt["effect"])
                && let Some(revision) = receipt["revision"].as_str().filter(|id| !id.is_empty())
            {
                row["revision"] = revision.into();
                row["effect"] = json!(effect);
                publication = match effect {
                    // A no-op may have refreshed a durable checkpoint.
                    PlanUpdateEffect::NoOp | PlanUpdateEffect::AlreadySatisfied => Publication::Observed,
                    PlanUpdateEffect::Initial | PlanUpdateEffect::StructuralRevision
                    | PlanUpdateEffect::StatusOnly | PlanUpdateEffect::ExplanationOnly => Publication::Committed,
                };
            }
        } else if patch_id.is_some() && receipt["changes_exact"] == true && receipt["manifest"].is_array() {
            // A failed suffix can leave a committed prefix.
            publication = match receipt_status::<PatchOutcome>(&receipt["outcome"]) {
                Some(PatchOutcome::Committed) => Publication::Committed,
                Some(PatchOutcome::Unchanged) => Publication::Observed,
                Some(PatchOutcome::Failed | PatchOutcome::Unknown) | None => Publication::Unknown,
            };
        }
        let hook = dispatch.tool_hook_may_run();
        let next = match publication {
            _ if hook => Next::InspectOwner,
            Publication::NoEffect => Next::ReconcileUnfinishedWork,
            Publication::Committed | Publication::Observed if name == UPDATE_PLAN_TOOL_NAME => Next::UseRecordedRevision,
            Publication::Committed | Publication::Observed | Publication::Historical => Next::VerifyManifest,
            Publication::Unknown => Next::InspectOwner,
        };
        row["publication"] = json!(publication);
        if hook {
            row["hook_effects"] = json!(ToolEffectsState::Unknown);
        }
        row["next_action"] = json!(next);
        Self(Some(row))
    }

    pub(in crate::tools::code_mode) fn attach(&self, mut entry: Value) -> Value {
        if let Some(operation) = &self.0 {
            entry["operation"] = operation.clone();
        }
        entry
    }
}

#[derive(Default)]
pub(in crate::tools::code_mode) struct Recovery {
    pub(in crate::tools::code_mode) rows: Vec<Value>,
    pub(in crate::tools::code_mode) directory: bool,
    pub(in crate::tools::code_mode) omitted: usize,
    pub(in crate::tools::code_mode) all_reported: bool,
}

impl Recovery {
    pub(super) fn from_packet(packet: &CodeModePacketReceipt) -> Self {
        // Keep call_id as the join key into the original result or directory.
        // This packet may be only the tail after a yield, not the whole cell.
        const MAX_OPERATIONS: usize = 4;
        let mut recovery = Self::default();
        for entry in packet.nested_recovery.values() {
            let Some(operation) = entry.get("operation") else { continue };
            if recovery.rows.len() == MAX_OPERATIONS {
                recovery.omitted += 1;
                continue;
            }
            let mut row = operation.clone();
            row["call_id"] = entry["call_id"].clone();
            row["tool_name"] = entry["tool_name"].clone();
            recovery.rows.push(row);
        }
        recovery.all_reported = packet.owner_observed && !recovery.rows.is_empty()
            && recovery.rows.len() == packet.nested_calls_admitted
            && packet.settled_calls.count() == packet.nested_calls_admitted
            && packet.unsettled_nested_calls.is_empty()
            && recovery.rows.iter().all(|row| {
                row.get("hook_effects").is_none()
                    && matches!(receipt_status::<Publication>(&row["publication"]),
                        Some(Publication::Committed | Publication::Observed))
            });
        recovery
    }
}
