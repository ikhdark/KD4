//! Asks the user a question and returns the accepted answer.

mod arguments;
mod artifact_handoff;

use crate::FunctionCallError;
use crate::plan_store::SCOPE_REDUCTION_QUESTION_PREFIX;
use crate::state::UserInputOutcome;
use crate::tools::context::ToolCallSource;
use crate::tools::context::ToolInvocation;
use crate::tools::context::ToolPayload;
use crate::tools::context::boxed_tool_output;
use codex_tools::builtin_specs::ArtifactHandoffStatus;
use codex_tools::builtin_specs::REQUEST_USER_INPUT_TOOL_NAME;
use codex_tools::builtin_specs::create_request_user_input_tool;
use codex_tools::builtin_specs::normalize_request_user_input_args;
use crate::tools::registry::CoreToolRuntime;
use crate::tools::registry::ToolExecutionTiming;
use crate::tools::registry::ToolExecutor;
use codex_protocol::request_user_input::RequestUserInputDisposition;
use codex_protocol::request_user_input::RequestUserInputQuestion;
use codex_protocol::request_user_input::RequestUserInputResponse;
use codex_protocol::tool_failure::ToolFailure;
use codex_protocol::tool_failure::ToolFailureCode;
use codex_tools::JsonToolOutput;
use codex_tools::ToolName;
use codex_tools::ToolSpec;
use arguments::parse_tool_args;
use arguments::scope_reduction_error;
use artifact_handoff::ARTIFACT_PICKER_TIMEOUT_MS;
use artifact_handoff::handoff_error;
use artifact_handoff::observe_artifacts;
use artifact_handoff::same_artifacts;

pub struct RequestUserInputHandler;

impl ToolExecutor<ToolInvocation> for RequestUserInputHandler {
    fn tool_name(&self) -> ToolName {
        ToolName::plain(REQUEST_USER_INPUT_TOOL_NAME)
    }

    fn spec(&self) -> ToolSpec {
        create_request_user_input_tool()
    }

    fn handle(&self, invocation: ToolInvocation) -> codex_tools::ToolExecutorFuture<'_> {
        Box::pin(self.handle_call(invocation))
    }
}

impl RequestUserInputHandler {
    async fn handle_call(
        &self,
        invocation: ToolInvocation,
    ) -> Result<Box<dyn crate::tools::context::ToolOutput>, FunctionCallError> {
        let session = &invocation.session;
        let turn = &invocation.step_context.turn;
        if !turn.supports_interactive_user_input() {
            return Err(user_input_not_started(
                ToolFailureCode::Failed,
                "request_user_input is unavailable in this noninteractive session",
                "noninteractive_session",
            ));
        }
        let arguments = match &invocation.payload {
            ToolPayload::Function { arguments } => arguments,
            _ => {
                return Err(FunctionCallError::RespondToModel(format!(
                    "{REQUEST_USER_INPUT_TOOL_NAME} handler received unsupported payload"
                )));
            }
        };

        let (args, handoff, scope_reduction) = parse_tool_args(arguments)?;
        let mut args =
            normalize_request_user_input_args(args).map_err(|error| {
                user_input_not_started(ToolFailureCode::InvalidInput, error, "invalid_questions")
            })?;
        if args.questions.iter().any(|question| question.id.starts_with(SCOPE_REDUCTION_QUESTION_PREFIX)) {
            return Err(scope_reduction_error("the generated question ID namespace is reserved"));
        }
        let direct_root = !turn.session_source.is_non_root_agent()
            && invocation.source == ToolCallSource::Direct;
        let (reduction_question, handoff) = match (scope_reduction, handoff) {
            (Some(reduction), None) if direct_root && args.questions.len() == 1 => {
                let question = session.services.plan_store.scope_reduction_question(
                    &reduction.expected_revision, reduction.target_ids,
                ).await.map_err(|error| scope_reduction_error(&error))?;
                (Some(question), None)
            }
            (Some(_), _) => {
                return Err(scope_reduction_error("requires one declared question in a direct root tool call and cannot be combined with artifact handoff"));
            }
            (None, Some(_)) if !direct_root => {
                return Err(handoff_error("artifact handoff requires the ordinary root turn"));
            }
            (None, handoff) => (None, handoff),
        };
        let offered = if let Some(artifacts) = handoff.as_ref() {
            let [question] = args.questions.as_mut_slice() else {
                return Err(handoff_error("artifact handoff requires one question"));
            };
            let Some([first, second]) = question.options.as_deref_mut() else {
                return Err(handoff_error("artifact handoff requires two displayed options"));
            };
            let first_label = first.label.trim();
            let second_label = second.label.trim();
            if question.is_secret
                || first_label.is_empty()
                || second_label.is_empty()
                || first_label == second_label
            {
                return Err(handoff_error(
                    "artifact handoff requires distinct, nonblank, non-secret choices",
                ));
            }
            let observed = observe_artifacts(&invocation, artifacts)
                .await
                .ok_or_else(|| handoff_error("the two artifact paths and verified hashes do not match"))?;
            if observed[0].source_identity == observed[1].source_identity {
                return Err(handoff_error("artifact handoff requires distinct artifacts"));
            }
            // Show the actual target and effect that the host will dispatch,
            // not an artifact identity asserted only in model-written prose.
            for (option, artifact) in [first, second].into_iter().zip(&observed) {
                option.description = format!(
                    "Return the verified path and checksum without running anything: {} (SHA-256 {}).",
                    artifact.path, artifact.sha256,
                );
            }
            Some((question.clone(), observed))
        } else {
            None
        };
        // A user-owned decision stays pending even if no plan has been
        // recorded. Keep the dedicated artifact picker's lifecycle separate.
        let auto_resolution_ms = offered.as_ref().map(|_| ARTIFACT_PICKER_TIMEOUT_MS);
        let questions = args.questions.clone();
        if let Some(question) = &reduction_question {
            args.questions = vec![question.clone()];
        }
        let response = session
            .request_user_input_with_optional_dismissal(
                turn.as_ref(),
                invocation.call_id.clone(),
                args,
                auto_resolution_ms,
                /*allow_dismissal*/ offered.is_some(),
            )
            .await
            .map_err(|_| {
                FunctionCallError::RespondToModel(format!(
                    "{REQUEST_USER_INPUT_TOOL_NAME} could not persist the accepted response"
                ))
            })?
            .ok_or_else(|| {
                FunctionCallError::RespondToModel(format!(
                    "{REQUEST_USER_INPUT_TOOL_NAME} was cancelled before receiving a response"
                ))
            })?;

        let (response, decision_id) = match response {
            UserInputOutcome::Response(response, decision_id) => (response, decision_id),
            UserInputOutcome::Dismissed => {
                let receipt = serde_json::json!({"status": ArtifactHandoffStatus::Dismissed});
                let content = serde_json::json!({
                    "answers": {},
                    "interrupted": false,
                    "disposition": RequestUserInputDisposition::Skipped,
                });
                return Ok(input_output(content, None, Some(receipt)));
            }
        };

        let mut content = serde_json::to_value(&response).map_err(|err| {
            FunctionCallError::Fatal(format!(
                "failed to serialize {REQUEST_USER_INPUT_TOOL_NAME} response: {err}"
            ))
        })?;

        if !response.interrupted {
            let (_guard, inputs) = session.plan_scope_inputs().await.map_err(|error| {
                FunctionCallError::Fatal(format!("failed to reconcile native input provenance: {error}"))
            })?;
            let mut provenance = inputs.reconciliation_value();
            if !reduction_question.as_ref().is_some_and(|question| {
                selected_option(question, &response) == Some(crate::plan_store::APPROVE_REDUCTION_INDEX as usize)
            }) && let Some(fields) = provenance.as_object_mut()
            {
                fields.remove("scope_reduction_approval");
            }
            content["scope_input_provenance"] = provenance;
        }

        // The native index is for dispatch only; preserve the ordinary provider
        // response shape and the accepted-input provenance for legacy callers.
        if let Some(answers) = content["answers"].as_object_mut() {
            if let Some(question) = &reduction_question
                && let Some(answer) = answers.remove(&question.id)
                && let [declared] = questions.as_slice()
            {
                answers.insert(declared.id.clone(), answer);
            }
            for answer in answers.values_mut().filter_map(serde_json::Value::as_object_mut) {
                answer.remove("selectedOptionIndex");
            }
        }
        if let (Some(artifacts), Some((question, offered))) = (handoff, offered) {
            if let Some(index) = selected_option(&question, &response) {
                let verified = observe_artifacts(&invocation, &artifacts).await;
                if let Some(verified) = verified.filter(|current| same_artifacts(&offered, current)) {
                    let artifact = &verified[index];
                    let receipt = serde_json::json!({
                        "status":ArtifactHandoffStatus::Selected,
                        "path":artifact.path,
                        "sha256":artifact.sha256,
                        "size":artifact.bytes_hashed,
                    });
                    return Ok(input_output(content, decision_id, Some(receipt)));
                }
                content["artifact_handoff"] = serde_json::json!({"status":ArtifactHandoffStatus::ArtifactStateChanged});
            } else {
                content["artifact_handoff"] = serde_json::json!({"status":ArtifactHandoffStatus::NoStructuredSelection});
            }
        }
        Ok(input_output(content, decision_id, None))
    }
}

fn input_output(
    mut content: serde_json::Value,
    decision_id: Option<String>,
    receipt: Option<serde_json::Value>,
) -> Box<dyn crate::tools::context::ToolOutput> {
    let mut signal = serde_json::Map::new();
    if let Some(id) = decision_id {
        signal.insert("accepted_decision_id".into(), id.into());
    }
    if let Some(receipt) = receipt {
        signal.insert("artifact_handoff_completion".into(), receipt.to_string().into());
        content["artifact_handoff"] = receipt;
    }
    let output = JsonToolOutput::new(content);
    if signal.is_empty() {
        boxed_tool_output(output)
    } else {
        boxed_tool_output(output.with_sampling_request_signal(signal.into()))
    }
}

fn user_input_not_started(
    code: ToolFailureCode,
    message: impl Into<String>,
    kind: &str,
) -> FunctionCallError {
    FunctionCallError::structured(ToolFailure::handler_refusal(code, message, kind))
}

fn selected_option(
    question: &RequestUserInputQuestion,
    response: &RequestUserInputResponse,
) -> Option<usize> {
    if response.interrupted || response.answers.len() != 1
        || response.disposition.as_ref().is_some_and(|disposition| {
            *disposition != RequestUserInputDisposition::Answered
        })
    {
        return None;
    }
    let answer = response.answers.get(&question.id)?;
    let index = usize::try_from(answer.selected_option_index?).ok()?;
    let option = question.options.as_ref()?.get(index)?;
    let [label] = answer.answers.as_slice() else {
        return None;
    };
    (label == &option.label).then_some(index)
}

impl CoreToolRuntime for RequestUserInputHandler {
    fn tool_execution_timing(&self) -> ToolExecutionTiming {
        ToolExecutionTiming::Interactive
    }
}
