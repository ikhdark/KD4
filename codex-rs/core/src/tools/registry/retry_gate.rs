//! Owns refusing a retry while an earlier attempt still needs recovery.

use crate::FunctionCallError;
use crate::tools::context::ToolCallSource;
use crate::tools::context::ToolDispatchState;
use crate::tools::context::ToolInvocation;
use crate::tools::context::ToolPayload;
use crate::tools::operation_history::OperationAttempt;

/// A refusal has settled the dispatch already.
pub(super) async fn admit_retry(
    invocation: &ToolInvocation,
    attempt: &mut OperationAttempt,
    dispatch_state: &ToolDispatchState,
) -> Result<(), FunctionCallError> {
    // Inspect the effective post-hook input at the existing dispatch owner,
    // after admission and immediately before handler entry. No new journal,
    // retry counter, or permission policy is introduced.
    let earlier = invocation.session.operation_attempt_advisory(attempt).await;
    // Even a declared case cannot replace an owner-issued continuation or
    // certify unknown effects. Missing or truncated evidence is not permission.
    let declared_repeatable = earlier.permits_declared_repeat(attempt)
        && matches!(
            (&invocation.source, &invocation.payload),
            (ToolCallSource::CodeMode { cell_id, .. }, ToolPayload::Function { arguments })
                if invocation.step_context.turn.extension_data
                    .get::<codex_verification::ledger::Ledger>()
                    .is_some_and(|ledger| ledger.expects(cell_id, arguments))
        );
    if !declared_repeatable && let Some(failure) = attempt.recovery_preflight(&earlier) {
        let error = FunctionCallError::structured(failure);
        dispatch_state.try_complete();
        dispatch_state.record_settlement(earlier.record, Some(error.failure()), true);
        return Err(error);
    }
    Ok(())
}
