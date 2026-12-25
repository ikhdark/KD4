//! Owns adding accepted user inputs to the ledger.

use std::sync::Arc;

use super::super::PlanLineage;

const PIN_SOURCE_HELP: &str =
    "pin source must cite authentic accepted user text, reconciled with later input; no changes were made. Available input provenance:";

pub(super) fn retain_cited_inputs(
    anchor_input: bool,
    pin: Vec<super::super::PinnedRequirementArg>,
    scope_change_reviewed_revision: Option<String>,
    scope_inputs: &Option<super::super::PlanScopeInputs>,
    lineage: &mut Arc<PlanLineage>,
) -> Result<(), String> {
    if anchor_input && let Some(inputs) = scope_inputs {
        for pinned in &inputs.initial_pins {
            if let Some(source) = &pinned.source {
                Arc::make_mut(lineage).retain_input(pinned.text.clone(), source.clone())
                    .map_err(|error| format!("could not identify accepted requirement: {error}"))?;
            }
        }
    }
    if !pin.is_empty() {
        let inputs = scope_inputs.as_ref().ok_or(
            "pinning requires authentic accepted user input; no changes were made"
        )?;
        for pinned in pin {
            if pinned.text.trim().is_empty() {
                return Err("pinned requirement text cannot be empty; no changes were made".into());
            }
            let source = pinned.source.or_else(|| inputs.latest_source());
            let source = source.as_ref().filter(|reference| inputs.permits(
                reference, scope_change_reviewed_revision.as_deref(),
            )).ok_or_else(|| format!(
                "{PIN_SOURCE_HELP} {}",
                inputs.reconciliation(
                    source.as_ref().map(|reference| reference.input_id.as_str()),
                    source.as_ref().map(|reference| reference.sha256.as_str()),
                )
            ))?;
            Arc::make_mut(lineage).retain_input(pinned.text, source.clone())
                .map_err(|error| format!("could not identify pinned requirement: {error}"))?;
        }
    }
    Ok(())
}
