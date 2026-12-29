//! Owns a tool's question to the user.

use std::collections::HashMap;
use std::sync::Arc;

use codex_app_server_protocol_types::RequestId;
use codex_app_server_protocol_types::ServerRequestPayload;
use codex_app_server_protocol_types::ToolRequestUserInputOption;
use codex_app_server_protocol_types::ToolRequestUserInputParams;
use codex_app_server_protocol_types::ToolRequestUserInputQuestion;
use codex_app_server_protocol_types::ToolRequestUserInputResponse;
use codex_core::CodexThread;
use codex_protocol::ThreadId;
use codex_protocol::protocol::Op;
use codex_protocol::request_user_input::RequestUserInputAnswer as CoreRequestUserInputAnswer;
use codex_protocol::request_user_input::RequestUserInputDisposition;
use codex_protocol::request_user_input::RequestUserInputEvent;
use codex_protocol::request_user_input::RequestUserInputResponse as CoreRequestUserInputResponse;
use tokio::sync::Mutex;
use tokio::sync::oneshot;
use tracing::error;

use crate::bespoke_event_handling::client_responses::finish_client_request;
use crate::outgoing_message::ClientRequestResult;
use crate::outgoing_message::ThreadScopedOutgoingMessageSender;
use crate::server_request_error::is_turn_transition_server_request_error;
use crate::thread_state::ThreadState;
use crate::thread_status::ThreadWatchActiveGuard;
use crate::thread_status::ThreadWatchManager;
use super::client_error_response;

async fn on_request_user_input_response(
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
            RequestUserInputDisposition::TransportError,
        ),
        answers: HashMap::new(),
        interrupted: true,
    }
}

fn request_user_input_response_from_client_result(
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
                            CoreRequestUserInputAnswer { answers: answer.answers },
                        )
                    })
                    .collect(),
            })
        }
        Ok(Err(err)) if is_turn_transition_server_request_error(&err) => None,
        Ok(Err(err)) => {
            error!(target: "codex_app_server_handlers::bespoke_event_handling", "{}", client_error_response(&err));
            Some(interrupted_request_user_input_response())
        }
        Err(err) => {
            error!(target: "codex_app_server_handlers::bespoke_event_handling", "request failed: {err:?}");
            Some(interrupted_request_user_input_response())
        }
    }
}

pub(in crate::bespoke_event_handling) async fn request_user_input(
    request: RequestUserInputEvent,
    conversation_id: ThreadId,
    conversation: Arc<CodexThread>,
    outgoing: ThreadScopedOutgoingMessageSender,
    thread_state: Arc<Mutex<ThreadState>>,
    thread_watch_manager: &ThreadWatchManager,
) {
    let user_input_guard = thread_watch_manager
        .note_user_input_requested(&conversation_id.to_string())
        .await;
    let questions = request
        .questions
        .into_iter()
        .map(|question| ToolRequestUserInputQuestion {
            id: question.id,
            header: question.header,
            question: question.question,
            is_other: question.is_other,
            is_secret: question.is_secret,
            options: question.options.map(|options| {
                options
                    .into_iter()
                    .map(|option| ToolRequestUserInputOption {
                        label: option.label,
                        description: option.description,
                    })
                    .collect()
            }),
        })
        .collect();
    let call_id = request.call_id.clone();
    let request_turn_id = request.turn_id.clone();
    let params = ToolRequestUserInputParams {
        thread_id: conversation_id.to_string(),
        turn_id: request.turn_id,
        item_id: request.call_id,
        questions,
        is_blocking: true,
        auto_resolution_ms: None,
    };
    let (pending_request_id, rx) = outgoing
        .send_request(ServerRequestPayload::ToolRequestUserInput(params))
        .await;
    tokio::spawn(async move {
        let response = request_user_input_response_from_client_result(rx.await);
        on_request_user_input_response(
            request_turn_id,
            call_id,
            pending_request_id,
            response,
            conversation,
            thread_state,
            user_input_guard,
        )
        .await;
    });
}
