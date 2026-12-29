//! Owns adding accepted user inputs to the ledger.

use std::sync::Arc;

use super::super::PlanLineage;
use super::super::PlanScopeInputs;

pub(super) fn retain_accepted_inputs(
    inputs: &PlanScopeInputs,
    lineage: &mut Arc<PlanLineage>,
) -> Result<(), String> {
    for input in &inputs.turn_inputs {
        Arc::make_mut(lineage).retain_input(input.text.clone(), input.source.clone())
            .map_err(|error| format!("could not identify accepted requirement: {error}"))?;
    }
    Ok(())
}
