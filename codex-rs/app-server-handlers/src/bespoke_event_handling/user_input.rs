//! Owns a tool's question to the user.

use std::collections::HashMap;
use std::sync::Arc;

use codex_app_server_protocol_types::RequestId;
use codex_app_server_protocol_types::ToolRequestUserInputResponse;
use codex_core::CodexThread;
use codex_protocol::protocol::Op;
use codex_protocol::request_user_input::RequestUserInputAnswer as CoreRequestUserInputAnswer;
use codex_protocol::request_user_input::RequestUserInputDisposition;
use codex_protocol::request_user_input::RequestUserInputQuestion;
use codex_protocol::request_user_input::RequestUserInputResponse as CoreRequestUserInputResponse;
use tokio::sync::Mutex;
use tokio::sync::oneshot;
use tracing::error;

use crate::bespoke_event_handling::client_responses::finish_client_request;
use crate::outgoing_message::ClientRequestResult;
use crate::server_request_error::is_turn_transition_server_request_error;
use crate::thread_state::ThreadState;
use crate::thread_status::ThreadWatchActiveGuard;

pub(in crate::bespoke_event_handling) fn recommended_user_input_response(
    questions: &[RequestUserInputQuestion],
) -> Option<CoreRequestUserInputResponse> {
    if questions.is_empty() {
        return None;
    }
    let answers = questions
        .iter()
        .map(|question| {
            if question.is_secret {
                return None;
            }
            let mut recommended = question
                .options
                .as_ref()?
                .iter()
                .filter(|option| option.label.trim_end().ends_with("(Recommended)"));
            let label = &recommended.next()?.label;
            if recommended.next().is_some() {
                return None;
            }
            Some((
                question.id.clone(),
                CoreRequestUserInputAnswer {
                    answers: vec![label.clone()],
                    selected_option_index: None,
                },
            ))
        })
        .collect::<Option<HashMap<_, _>>>()?;
    Some(CoreRequestUserInputResponse {
        answers,
        interrupted: false,
        disposition: Some(RequestUserInputDisposition::TimedOut),
    })
}

pub(in crate::bespoke_event_handling) async fn on_request_user_input_response(
    event_turn_id: String,
    call_id: String,
    pending_request_id: Option<RequestId>,
    response: Option<CoreRequestUserInputResponse>,
    conversation: Arc<CodexThread>,
    thread_state: Arc<Mutex<ThreadState>>,
    user_input_guard: ThreadWatchActiveGuard,
) {
    finish_client_request(&thread_state, pending_request_id, user_input_guard).await;
    let Some(response) = response else {
        return;
    };

    if let Err(err) = conversation
        .submit(Op::UserInputAnswer {
            id: event_turn_id,
            call_id: Some(call_id),
            response,
        })
        .await
    {
        error!(target: "codex_app_server_handlers::bespoke_event_handling", "failed to submit UserInputAnswer: {err}");
    }
}

fn interrupted_request_user_input_response() -> CoreRequestUserInputResponse {
    CoreRequestUserInputResponse {
        disposition: Some(
            codex_protocol::request_user_input::RequestUserInputDisposition::TransportError,
        ),
        answers: HashMap::new(),
        interrupted: true,
    }
}

pub(in crate::bespoke_event_handling) fn request_user_input_response_from_client_result(
    response: std::result::Result<ClientRequestResult, oneshot::error::RecvError>,
) -> Option<CoreRequestUserInputResponse> {
    match response {
        Ok(Ok(value)) => {
            let response = match serde_json::from_value::<ToolRequestUserInputResponse>(value) {
                Ok(response) => response,
                Err(err) => {
                    error!(target: "codex_app_server_handlers::bespoke_event_handling", "failed to deserialize ToolRequestUserInputResponse: {err}");
                    return Some(interrupted_request_user_input_response());
                }
            };
            Some(CoreRequestUserInputResponse {
                disposition: response.disposition,
                interrupted: response.interrupted,
                answers: response
                    .answers
                    .into_iter()
                    .map(|(id, answer)| {
                        (
                            id,
                            CoreRequestUserInputAnswer {
                                answers: answer.answers,
                                selected_option_index: answer.selected_option_index,
                            },
                        )
                    })
                    .collect(),
            })
        }
        Ok(Err(err)) if is_turn_transition_server_request_error(&err) => None,
        Ok(Err(err)) => {
            error!(target: "codex_app_server_handlers::bespoke_event_handling", "request failed with client error: {err:?}");
            Some(interrupted_request_user_input_response())
        }
        Err(err) => {
            error!(target: "codex_app_server_handlers::bespoke_event_handling", "request failed: {err:?}");
            Some(interrupted_request_user_input_response())
        }
    }
}
