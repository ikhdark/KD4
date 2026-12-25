//! Owns the final input of a dispatch after its pre-tool hook.

use std::path::PathBuf;
use std::sync::Arc;

use codex_command_analysis::command_mutation::CommandWorkspaceAccess;
use codex_tools::ToolName;

use crate::FunctionCallError;
use crate::elicitation::PendingDispatch;
use crate::tools::context::ToolInvocation;
use crate::tools::parallel::ToolCallRuntime;
use crate::tools::parallel::dispatch_task::DispatchTask;
use crate::tools::parallel::workspace_admission_error;
use crate::tools::parallel::workspace_classification::WorkspaceAdmission;
use crate::tools::parallel::workspace_classification::classify_workspace_call_at_admission;
use crate::tools::parallel::workspace_classification::native_file_classification;
use crate::tools::parallel::workspace_hooks::HOOK_USER_INTENT;
use crate::tools::parallel::workspace_hooks::PRE_HOOK_DISPATCH;
use crate::tools::router::ToolCall;
use crate::tools::tool_dispatch_trace::scope_tool_dispatch_timing;

/// The call as it will run, which a hook may have rewritten, with its classification.
pub(super) struct SettledDispatchInput {
    pub(super) evidence_call: ToolCall,
    pub(super) hook_notice: Option<String>,
    pub(super) admission_tool_name: ToolName,
    pub(super) command_access: CommandWorkspaceAccess,
    pub(super) workspace_admission_classification: crate::tool_history::WorkspaceCallClassification,
    pub(super) native_additions: Option<Vec<PathBuf>>,
    /// Reserved when the hook returned, and held until the handler is dispatched.
    pub(super) pending_dispatch: Option<PendingDispatch>,
}

impl DispatchTask {
    pub(super) async fn settle_dispatch_input(
        &self,
        dispatch_call: ToolCall,
        workspace_admission_hint: Option<WorkspaceAdmission>,
        native_additions: Option<Vec<PathBuf>>,
    ) -> Result<SettledDispatchInput, FunctionCallError> {
        let Self {
            runtime: ToolCallRuntime { session, step_context, tracker, code_mode_user_intent, .. },
            router,
            source,
            timing,
            dispatch_state,
            admission_cancellation_token,
            direct_workspace_classifications,
            ..
        } = self;
        let admission_tool_name = router.semantic_tool_name(&dispatch_call.tool_name);
        let reused_admission_hint = workspace_admission_hint.is_some();
        let (admission, mut command_access) = match workspace_admission_hint {
            Some(classification) => classification,
            None => classify_workspace_call_at_admission(
                admission_tool_name.name.to_string(),
                dispatch_call.payload.clone(),
                step_context,
            )
            .await
            .map_err(|error| FunctionCallError::Fatal(workspace_admission_error(error)))?,
        };
        let mut workspace_admission_classification = native_file_classification(
            admission,
            admission_tool_name.name.as_str(),
            &dispatch_call.payload,
            step_context,
            reused_admission_hint,
        ).await?;
        if let Some(slot) = direct_workspace_classifications {
            *slot.lock().unwrap_or_else(std::sync::PoisonError::into_inner) =
                Some((workspace_admission_classification.clone(), None));
        }
        let (evidence_call, hook_notice) = PRE_HOOK_DISPATCH.scope((), HOOK_USER_INTENT
            .scope(
                code_mode_user_intent.clone(),
                scope_tool_dispatch_timing(
                    Arc::clone(timing),
                    router.prepare_hook_input(ToolInvocation {
                        session: Arc::clone(session),
                        step_context: Arc::clone(step_context),
                        // Queued hooks belong to pre-admission caller lifetime.
                        // Once entered, run_workspace_hook retains their effects.
                        cancellation_token: admission_cancellation_token.clone(),
                        tracker: Arc::clone(tracker),
                        call_id: dispatch_call.call_id,
                        tool_name: dispatch_call.tool_name,
                        source: source.clone(),
                        payload: dispatch_call.payload,
                    }, dispatch_state),
                ),
            ))
            .await?;
        let pending_dispatch = Some(session.services.elicitations.reserve_dispatch().await);
        let hook_rewrote_input = hook_notice.is_some();
        let admission_tool_name = router.semantic_tool_name(&evidence_call.tool_name);
        if hook_rewrote_input {
            let (classification, rewritten_access) =
                classify_workspace_call_at_admission(
                    admission_tool_name.name.to_string(),
                    evidence_call.payload.clone(),
                    step_context,
                )
                .await
                .map_err(|error| FunctionCallError::Fatal(format!(
                    "rewritten {}", workspace_admission_error(error)
                )))?;
            // A hook may turn a read into a writer. Never retain
            // the original payload's admission proof after rewriting.
            command_access = rewritten_access;
            workspace_admission_classification = native_file_classification(
                classification,
                admission_tool_name.name.as_str(),
                &evidence_call.payload,
                step_context,
                false,
            ).await?;
            if let Some(slot) = direct_workspace_classifications
                && let Some((_, rewritten)) =
                    slot.lock().unwrap_or_else(std::sync::PoisonError::into_inner).as_mut()
            {
                *rewritten = Some(workspace_admission_classification.clone());
            }
        }
        let native_additions = if hook_rewrote_input {
            router.native_addition_paths(&evidence_call)
        } else {
            native_additions
        };
        Ok(SettledDispatchInput {
            evidence_call,
            hook_notice,
            admission_tool_name,
            command_access,
            workspace_admission_classification,
            native_additions,
            pending_dispatch,
        })
    }
}
