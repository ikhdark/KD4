use crate::FunctionCallError;
use crate::plan_store::SCOPE_REDUCTION_QUESTION_PREFIX;
use crate::state::UserInputOutcome;
use crate::tools::context::ToolCallSource;
use crate::tools::context::ToolInvocation;
use crate::tools::context::ToolPayload;
use crate::tools::context::boxed_tool_output;
use crate::tools::handlers::checksum_file::FileChecksum;
use crate::tools::handlers::checksum_file::checksum_source;
use crate::tools::handlers::checksum_file::is_sha256_hex;
use crate::tools::handlers::deserialize_argument_value;
use crate::tools::handlers::parse_function_argument_value;
use codex_tools::builtin_specs::ArtifactHandoffStatus;
use codex_tools::builtin_specs::REQUEST_USER_INPUT_TOOL_NAME;
use codex_tools::builtin_specs::create_request_user_input_tool;
use codex_tools::builtin_specs::normalize_request_user_input_args;
use crate::tools::registry::CoreToolRuntime;
use crate::tools::registry::ToolExecutionTiming;
use crate::tools::registry::ToolExecutor;
use codex_protocol::request_user_input::RequestUserInputArgs;
use codex_protocol::request_user_input::RequestUserInputDisposition;
use codex_protocol::request_user_input::RequestUserInputQuestion;
use codex_protocol::request_user_input::RequestUserInputResponse;
use codex_protocol::tool_failure::ToolFailure;
use codex_protocol::tool_failure::ToolFailureCode;
use codex_tools::JsonToolOutput;
use codex_tools::ToolName;
use codex_tools::ToolSpec;

const ARTIFACT_PICKER_TIMEOUT_MS: u64 = 5 * 60 * 1_000;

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

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ArtifactBinding {
    path: String,
    sha256: String,
}

type ArtifactBindings = [ArtifactBinding; 2];

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ScopeReductionBinding {
    expected_revision: String,
    target_ids: Vec<String>,
}

fn user_input_not_started(
    code: ToolFailureCode,
    message: impl Into<String>,
    kind: &str,
) -> FunctionCallError {
    FunctionCallError::structured(ToolFailure::handler_refusal(code, message, kind))
}

fn scope_reduction_error(message: &str) -> FunctionCallError {
    user_input_not_started(
        ToolFailureCode::InvalidInput,
        format!("Scope reduction not authorized: {message}"),
        "scope_reduction_question_rejected",
    )
}

fn handoff_error(message: &str) -> FunctionCallError {
    user_input_not_started(
        ToolFailureCode::InvalidInput,
        format!("No artifact selected: {message}"),
        "artifact_handoff_rejected",
    )
}

fn parse_tool_args(
    arguments: &str,
) -> Result<(RequestUserInputArgs, Option<ArtifactBindings>, Option<ScopeReductionBinding>), FunctionCallError> {
    let mut value = parse_function_argument_value(arguments)?;
    let Some(fields) = value.as_object_mut() else {
        return parse_user_input_with_header_fallback(value).map(|args| (args, None, None));
    };
    let reduction = fields.remove("scope_reduction").map(|value| {
        serde_json::from_value(value).map_err(|_| scope_reduction_error("expected an exact revision and target IDs"))
    }).transpose()?;
    let artifact_handoff = fields.remove("artifact_handoff").map(|value| {
        let artifacts: ArtifactBindings = serde_json::from_value(value)
            .map_err(|_| handoff_error("expected exactly two path and SHA-256 bindings"))?;
        if !artifacts.iter().all(|artifact| {
            std::path::Path::new(&artifact.path).is_absolute()
                && is_sha256_hex(&artifact.sha256)
        }) {
            return Err(handoff_error("expected two absolute paths and 64-hex SHA-256 values"));
        }
        Ok(artifacts)
    }).transpose()?;
    parse_user_input_with_header_fallback(value).map(|args| (args, artifact_handoff, reduction))
}

async fn observe_artifacts(
    invocation: &ToolInvocation,
    artifacts: &ArtifactBindings,
) -> Option<[FileChecksum; 2]> {
    async fn observe(invocation: &ToolInvocation, artifact: &ArtifactBinding) -> Option<FileChecksum> {
        let current = checksum_source(invocation, &artifact.path).await.ok()?;
        current.sha256.eq_ignore_ascii_case(&artifact.sha256).then_some(current)
    }
    // Use the same cancellable, sandboxed owner as the ordinary checksum tool.
    let (first, second) = tokio::join!(
        observe(invocation, &artifacts[0]),
        observe(invocation, &artifacts[1]),
    );
    Some([first?, second?])
}

fn same_artifacts(offered: &[FileChecksum; 2], verified: &[FileChecksum; 2]) -> bool {
    offered.iter().zip(verified).all(|(offered, verified)| {
        offered.source_identity == verified.source_identity
            && offered.environment_id == verified.environment_id
            && offered.path == verified.path
            && offered.sha256 == verified.sha256
            && offered.bytes_hashed == verified.bytes_hashed
    })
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

/// A display label must not buy a model round to regenerate the whole question.
/// Keep the public protocol strict; repair only this tool's presentation field,
/// preserving its complete text in the question before validating again.
fn parse_user_input_with_header_fallback(
    mut value: serde_json::Value,
) -> Result<RequestUserInputArgs, FunctionCallError> {
    let original_error = match deserialize_argument_value(&value) {
        Ok(args) => return Ok(args),
        Err(error) => error,
    };
    let Some(questions) = value
        .get_mut("questions")
        .and_then(serde_json::Value::as_array_mut)
    else {
        return Err(original_error);
    };
    let mut repaired = false;
    for question in questions {
        let (Some(header), Some(prompt)) = (
            question.get("header").and_then(serde_json::Value::as_str),
            question.get("question").and_then(serde_json::Value::as_str),
        ) else {
            continue;
        };
        if !codex_protocol::request_user_input::question_header_too_long(header) {
            continue;
        }
        let prefix_len = codex_protocol::request_user_input::MAX_QUESTION_HEADER_CHARS - 1;
        let short = format!("{}…", header.chars().take(prefix_len).collect::<String>());
        let full_prompt = format!("{header}\n\n{prompt}");
        question["header"] = short.into();
        question["question"] = full_prompt.into();
        repaired = true;
    }
    if !repaired {
        return Err(original_error);
    }
    // Never relax IDs, choice counts, unknown fields, or approval semantics.
    deserialize_argument_value(&value)
}

impl CoreToolRuntime for RequestUserInputHandler {
    fn tool_execution_timing(&self) -> ToolExecutionTiming {
        ToolExecutionTiming::Interactive
    }
}

