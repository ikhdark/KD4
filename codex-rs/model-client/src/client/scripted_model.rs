//! An in-process stand-in for the Responses service, behind the ordinary connection.
//!
//! Request assembly, encoding, event decoding and accounting stay the production
//! code. Only the peer of the WebSocket changes, so no account or socket is needed.

use std::pin::Pin;
use std::sync::Arc;

use codex_api::Provider as ApiProvider;
use codex_api::ResponsesWebsocketConnection as ApiWebSocketConnection;
use codex_api::WebSocketConnection;
use codex_api::WebsocketTelemetry;
use codex_model_provider::unauthenticated_auth_provider;
use codex_model_provider_info::STREAM_IDLE_TIMEOUT;
use codex_protocol::ThreadId;
use futures::SinkExt;
use futures::StreamExt;
use http::HeaderMap as ApiHeaderMap;
use serde_json::Value;
use serde_json::json;
use tokio::io::DuplexStream;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tokio_tungstenite::tungstenite::protocol::Role;

use super::CurrentClientSetup;

const IN_PROCESS_BUFFER_BYTES: usize = 1024 * 1024;

/// One request as the service would see it, with inherited history restored.
pub struct ScriptedRequest {
    pub thread_id: ThreadId,
    /// The transmitted `response.create` body. Its `input` holds the complete history.
    pub body: Value,
}

/// What the model side answers.
pub enum ScriptedReply {
    Response {
        /// Responses output items, in order.
        items: Vec<Value>,
        /// Responses `usage` object.
        usage: Value,
    },
    /// The response starts, unless there is no item, and ends without completing.
    Interrupted { items: Vec<Value>, by: ScriptedInterruption },
    /// Nothing answers this request. The consumer gets a terminal provider error.
    Refused { message: String },
}

/// What ends a response that does not complete.
#[derive(Clone, Debug)]
pub enum ScriptedInterruption {
    /// The service closes the socket, with this code if it gives one.
    Close(Option<u16>),
    /// The connection is lost without a close frame.
    Dropped,
    /// The members of a wire `error` event besides its type. The socket stays open.
    Error(serde_json::Map<String, Value>),
}

pub type ScriptedReplyFuture = Pin<Box<dyn Future<Output = ScriptedReply> + Send>>;

/// Decides each reply. Called once per physical request, in request order for one thread.
pub trait ScriptedModel: std::fmt::Debug + Send + Sync {
    fn reply(&self, request: ScriptedRequest) -> ScriptedReplyFuture;
}

/// The setup of a request that no account pays for and no endpoint receives.
pub(super) fn client_setup() -> CurrentClientSetup {
    CurrentClientSetup {
        auth: None,
        api_provider: ApiProvider::chatgpt_codex(ApiHeaderMap::new()),
        auth_policy_epoch: None,
        api_auth: unauthenticated_auth_provider(),
        include_attestation: false,
    }
}

pub(super) async fn connect(
    model: Arc<dyn ScriptedModel>,
    thread_id: ThreadId,
    telemetry: Arc<dyn WebsocketTelemetry>,
) -> ApiWebSocketConnection {
    let (client, server) = tokio::io::duplex(IN_PROCESS_BUFFER_BYTES);
    // Ends with the connection: dropping the client half closes the stream.
    tokio::spawn(serve(model, thread_id, server));
    ApiWebSocketConnection::in_process(
        WebSocketConnection::in_process(client).await,
        STREAM_IDLE_TIMEOUT,
        Some(telemetry),
    )
}

async fn serve(model: Arc<dyn ScriptedModel>, thread_id: ThreadId, stream: DuplexStream) {
    let mut socket = WebSocketStream::from_raw_socket(stream, Role::Server, None).await;
    let mut accepted: Option<AcceptedResponse> = None;
    while let Some(Ok(message)) = socket.next().await {
        let Message::Text(text) = message else {
            continue;
        };
        let response_id = format!("resp_{}", uuid::Uuid::now_v7().simple());
        let reply = match restore_history(text.as_str(), accepted.take()) {
            Ok(body) => {
                let input = body["input"].as_array().cloned().unwrap_or_default();
                (model.reply(ScriptedRequest { thread_id, body }).await, input)
            }
            Err(message) => (ScriptedReply::Refused { message }, Vec::new()),
        };
        let mut interruption = None;
        let events = match reply {
            (ScriptedReply::Response { items, usage }, mut history) => {
                let events = response_events(&response_id, &items, &usage);
                history.extend(items);
                accepted = Some(AcceptedResponse { id: response_id, history });
                events
            }
            (ScriptedReply::Interrupted { items, by }, _) => {
                interruption = Some(by);
                if items.is_empty() { Vec::new() } else { started_events(&response_id, &items) }
            }
            (ScriptedReply::Refused { message }, _) => vec![json!({
                "type": "response.failed",
                "response": {
                    "id": response_id,
                    "error": {"code": "invalid_prompt", "message": message},
                },
            })],
        };
        for event in events {
            if socket.send(Message::text(event.to_string())).await.is_err() {
                return;
            }
        }
        let last = match interruption {
            None => continue,
            Some(ScriptedInterruption::Error(mut event)) => {
                event.insert("type".to_string(), json!("error"));
                Message::text(Value::Object(event).to_string())
            }
            Some(ScriptedInterruption::Close(code)) => {
                Message::Close(code.map(|code| CloseFrame { code: code.into(), reason: "scripted".into() }))
            }
            // Dropping the service half ends the stream after the events already sent.
            Some(ScriptedInterruption::Dropped) => return,
        };
        // A close frame also ends this loop: the client's reply to it is the last message.
        if socket.send(last).await.is_err() {
            return;
        }
    }
}

/// The history a later request on the same connection may name instead of resending.
struct AcceptedResponse {
    id: String,
    history: Vec<Value>,
}

fn restore_history(text: &str, accepted: Option<AcceptedResponse>) -> Result<Value, String> {
    let mut body: Value =
        serde_json::from_str(text).map_err(|error| format!("request is not JSON: {error}"))?;
    let Some(previous) = body["previous_response_id"].as_str() else {
        return Ok(body);
    };
    let Some(accepted) = accepted.filter(|accepted| accepted.id == previous) else {
        return Err("request names a previous response this connection did not complete".into());
    };
    let mut history = accepted.history;
    if let Some(suffix) = body["input"].as_array_mut() {
        history.append(suffix);
    }
    body["input"] = Value::Array(history);
    Ok(body)
}

fn started_events(response_id: &str, items: &[Value]) -> Vec<Value> {
    let mut events = vec![json!({"type": "response.created", "response": {"id": response_id}})];
    events.extend(items.iter().enumerate().map(|(index, item)| {
        json!({"type": "response.output_item.done", "output_index": index, "item": item})
    }));
    events
}

fn response_events(response_id: &str, items: &[Value], usage: &Value) -> Vec<Value> {
    let mut events = started_events(response_id, items);
    events.push(json!({
        "type": "response.completed",
        "response": {"id": response_id, "status": "completed", "usage": usage},
    }));
    events
}
