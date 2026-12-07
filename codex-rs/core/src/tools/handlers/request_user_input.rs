use crate::FunctionCallError;
use crate::state::UserInputOutcome;
use crate::tools::context::ToolCallSource;
use crate::tools::context::ToolInvocation;
use crate::tools::context::ToolPayload;
use crate::tools::context::boxed_tool_output;
use crate::tools::handlers::checksum_file::FileChecksum;
use crate::tools::handlers::checksum_file::checksum_source;
use crate::tools::handlers::parse_arguments;
use crate::tools::handlers::request_user_input_spec::REQUEST_USER_INPUT_TOOL_NAME;
use crate::tools::handlers::request_user_input_spec::create_request_user_input_tool;
use crate::tools::handlers::request_user_input_spec::normalize_request_user_input_args;
use crate::tools::handlers::request_user_input_spec::request_user_input_tool_description;
use crate::tools::handlers::request_user_input_spec::request_user_input_unavailable_message;
use crate::tools::registry::CoreToolRuntime;
use crate::tools::registry::ToolExecutionTiming;
use crate::tools::registry::ToolExecutor;
use codex_protocol::config_types::ModeKind;
use codex_protocol::request_user_input::RequestUserInputArgs;
use codex_protocol::request_user_input::RequestUserInputDisposition;
use codex_protocol::request_user_input::RequestUserInputQuestion;
use codex_protocol::request_user_input::RequestUserInputResponse;
use codex_tools::JsonToolOutput;
use codex_tools::ToolName;
use codex_tools::ToolSpec;

const RECOMMENDED_ANSWER_TIMEOUT_MS: u64 = 5 * 60 * 1_000;

pub struct RequestUserInputHandler {
    pub available_modes: Vec<ModeKind>,
}

impl ToolExecutor<ToolInvocation> for RequestUserInputHandler {
    fn tool_name(&self) -> ToolName {
        ToolName::plain(REQUEST_USER_INPUT_TOOL_NAME)
    }

    fn spec(&self) -> ToolSpec {
        create_request_user_input_tool(request_user_input_tool_description(&self.available_modes))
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
        let arguments = match &invocation.payload {
            ToolPayload::Function { arguments } => arguments,
            _ => {
                return Err(FunctionCallError::RespondToModel(format!(
                    "{REQUEST_USER_INPUT_TOOL_NAME} handler received unsupported payload"
                )));
            }
        };

        let mode = session.collaboration_mode().await.mode;
        if let Some(message) = request_user_input_unavailable_message(mode, &self.available_modes) {
            return Err(FunctionCallError::RespondToModel(message));
        }

        let (args, handoff) = parse_tool_args(arguments)?;
        let mut args =
            normalize_request_user_input_args(args).map_err(FunctionCallError::RespondToModel)?;
        let offered = if let Some(artifacts) = handoff.as_ref() {
            if mode != ModeKind::Default || turn.session_source.is_non_root_agent()
                || invocation.source != ToolCallSource::Direct
            {
                return Err(handoff_error("artifact handoff requires the ordinary root turn"));
            }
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
        let decision_admission = crate::session::turn_execution::declarations::admit_questions(
            &invocation, &args.questions,
        ).map_err(FunctionCallError::RespondToModel)?;
        let questions = args.questions.clone();
        let response = session
            .request_user_input_with_optional_dismissal(
                turn.as_ref(),
                invocation.call_id.clone(),
                args,
                Some(RECOMMENDED_ANSWER_TIMEOUT_MS),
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

        let response = match response {
            UserInputOutcome::Response(response) => {
                // An owner-settled choice answers the declaration, not the task.
                // Legacy/partial replies without a usable answer stay unresolved.
                decision_admission.settle(&questions, |id| {
                    !response.interrupted && response.answers.get(id).is_some_and(|answer| {
                        answer.answers.iter().any(|value| !value.trim().is_empty())
                    })
                });
                response
            }
            UserInputOutcome::Dismissed => {
                decision_admission.settle(&questions, |_| true);
                let receipt = serde_json::json!({"status": "dismissed"});
                let content = serde_json::json!({
                    "answers": {},
                    "interrupted": false,
                    "disposition": "skipped",
                    "artifact_handoff": receipt,
                });
                return Ok(artifact_completion(content, receipt));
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
            content["scope_input_provenance"] = inputs.reconciliation_value();
        }

        // The native index is for dispatch only; preserve the ordinary provider
        // response shape and the accepted-input provenance for legacy callers.
        if let Some(answers) = content["answers"].as_object_mut() {
            for answer in answers.values_mut().filter_map(serde_json::Value::as_object_mut) {
                answer.remove("selectedOptionIndex");
            }
        }
        if let (Some(artifacts), Some((question, offered))) = (handoff, offered) {
            if let Some(index) = selected_artifact(&question, &response) {
                let verified = observe_artifacts(&invocation, &artifacts).await;
                if let Some(verified) = verified.filter(|current| same_artifacts(&offered, current)) {
                    let artifact = &verified[index];
                    let receipt = serde_json::json!({
                        "status":"selected",
                        "path":artifact.path,
                        "sha256":artifact.sha256,
                        "size":artifact.bytes_hashed,
                    });
                    content["artifact_handoff"] = receipt.clone();
                    return Ok(artifact_completion(content, receipt));
                }
                content["artifact_handoff"] = serde_json::json!({"status":"artifact_state_changed"});
            } else {
                content["artifact_handoff"] = serde_json::json!({"status":"no_structured_selection"});
            }
        }
        Ok(boxed_tool_output(JsonToolOutput::new(content)))
    }
}

fn artifact_completion(
    content: serde_json::Value,
    receipt: serde_json::Value,
) -> Box<dyn crate::tools::context::ToolOutput> {
    boxed_tool_output(JsonToolOutput::new(content).with_sampling_request_signal(
        serde_json::json!({"artifact_handoff_completion": receipt.to_string()}),
    ))
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ArtifactBinding {
    path: String,
    sha256: String,
}

type ArtifactBindings = [ArtifactBinding; 2];

fn handoff_error(message: &str) -> FunctionCallError {
    FunctionCallError::RespondToModel(format!("No artifact selected: {message}"))
}

fn parse_tool_args(
    arguments: &str,
) -> Result<(RequestUserInputArgs, Option<ArtifactBindings>), FunctionCallError> {
    let mut value: serde_json::Value = parse_arguments(arguments)?;
    let Some(artifact_handoff) = value.as_object_mut().and_then(|args| args.remove("artifact_handoff")) else {
        return parse_user_input_with_header_fallback(arguments).map(|args| (args, None));
    };
    let artifact_handoff: ArtifactBindings = serde_json::from_value(artifact_handoff)
        .map_err(|_| handoff_error("expected exactly two path and SHA-256 bindings"))?;
    if !artifact_handoff.iter().all(|artifact| {
        std::path::Path::new(&artifact.path).is_absolute()
            && artifact.sha256.len() == 64
            && artifact.sha256.bytes().all(|byte| byte.is_ascii_hexdigit())
    }) {
        return Err(handoff_error("expected two absolute paths and 64-hex SHA-256 values"));
    }
    parse_user_input_with_header_fallback(&value.to_string())
        .map(|args| (args, Some(artifact_handoff)))
}

async fn observe_artifacts(
    invocation: &ToolInvocation,
    artifacts: &ArtifactBindings,
) -> Option<[FileChecksum; 2]> {
    async fn observe(invocation: &ToolInvocation, artifact: &ArtifactBinding) -> Option<FileChecksum> {
        let current = checksum_source(invocation, &artifact.path, None).await.ok()?;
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

fn selected_artifact(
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
    arguments: &str,
) -> Result<RequestUserInputArgs, FunctionCallError> {
    let original_error = match parse_arguments::<RequestUserInputArgs>(arguments) {
        Ok(args) => return Ok(args),
        Err(error) => error,
    };
    let mut value: serde_json::Value = parse_arguments(arguments)?;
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
        if header.chars().nth(12).is_none() {
            continue;
        }
        let short = format!("{}…", header.chars().take(11).collect::<String>());
        let full_prompt = format!("{header}\n\n{prompt}");
        question["header"] = short.into();
        question["question"] = full_prompt.into();
        repaired = true;
    }
    if !repaired {
        return Err(original_error);
    }
    // Never relax IDs, choice counts, unknown fields, or approval semantics.
    serde_json::from_value(value).map_err(|error| {
        FunctionCallError::RespondToModel(format!("failed to parse function arguments: {error}"))
    })
}

impl CoreToolRuntime for RequestUserInputHandler {
    fn tool_execution_timing(&self) -> ToolExecutionTiming {
        ToolExecutionTiming::Interactive
    }
}

