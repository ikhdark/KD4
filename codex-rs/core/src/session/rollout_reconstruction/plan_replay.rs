//! Owns restoring the plan from its durable records.

use super::super::*;

pub(super) const PLAN_GAP_ID: &str = "msg_plan_reconstruction_gap";

pub(super) const PLAN_GAP_TEXT: &str = "<plan_reconstruction_gap>Original plan scope could not be fully reconstructed from the surviving owner history. The restored checklist is not a complete original-requirement ledger. Recover the missing durable history before relying on checklist completion.</plan_reconstruction_gap>";

pub(crate) fn is_plan_reconstruction_notice(item: &ResponseItem) -> bool {
    matches!(item, ResponseItem::Message { id: Some(id), role, .. }
        if role == "developer" && id.as_str().strip_prefix(PLAN_GAP_ID)
            .is_some_and(|suffix| suffix.starts_with('_')))
}
