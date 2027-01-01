//! Explains deferred discovery without inspecting or naming hidden tools.

use codex_protocol::tool_failure::ToolFailure;
use codex_protocol::tool_failure::ToolFailureCode;
use serde_json::Value;
use serde_json::json;

use crate::FunctionCallError;

use super::ToolSearchHandler;
use super::ToolSearchResult;

#[derive(serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum SearchReason {
    NoMatchInScope,
    WorkerScope,
    UnknownSource,
    UnmatchedIdentifier,
    AmbiguousName,
    ResultLimit,
    ContractOmitted,
    WeakMatch,
}

impl ToolSearchResult {
    fn incomplete_reasons(&self) -> impl Iterator<Item = SearchReason> {
        [
            (!self.enumeration_complete, SearchReason::ResultLimit),
            (
                self.omitted_result_count != 0 || !self.supplemental_tools.is_empty(),
                SearchReason::ContractOmitted,
            ),
            (!self.unmatched_identifiers.is_empty(), SearchReason::UnmatchedIdentifier),
            (!self.unactivated_matches.is_empty(), SearchReason::WeakMatch),
            (self.exact_name_ambiguity.is_some(), SearchReason::AmbiguousName),
        ]
        .into_iter()
        .filter_map(|(applies, reason)| applies.then_some(reason))
    }
}

impl ToolSearchHandler {
    // Completeness determines both cache admission and the returned status.
    // A complete empty enumeration is still complete, but only within scope.
    pub(super) fn search_complete(&self, result: &ToolSearchResult) -> bool {
        self.cache_context["inventory_gaps"].as_array().is_some_and(Vec::is_empty)
            && result.incomplete_reasons().next().is_none()
    }

    fn scope_reasons(&self, include_scope: bool) -> Vec<Value> {
        let mut reasons = self.cache_context["inventory_gaps"].as_array().cloned()
            .unwrap_or_else(|| vec![json!(crate::session::step_context::McpDiscoveryGap::InventoryUnavailable)]);
        if include_scope && self.cache_context["worker_scope"] == true {
            reasons.push(json!(SearchReason::WorkerScope));
        }
        reasons
    }

    pub(super) fn reason_codes(&self, result: &ToolSearchResult) -> Vec<Value> {
        let empty = result.activation_tools.is_empty();
        let mut reasons = self.scope_reasons(empty || !result.unmatched_identifiers.is_empty());
        reasons.extend(result.incomplete_reasons().map(|reason| json!(reason)));
        if empty && self.search_complete(result) {
            reasons.push(json!(SearchReason::NoMatchInScope));
        }
        reasons
    }

    pub(super) fn discovery_failure(&self, reason: SearchReason, message: String) -> FunctionCallError {
        let mut reasons = self.scope_reasons(true);
        reasons.push(json!(reason));
        let mut failure = ToolFailure::no_effects(ToolFailureCode::Failed, message)
            .with_completed_execution();
        failure.details = Some(json!({ "reason_codes": reasons }));
        FunctionCallError::structured(failure)
    }
}
