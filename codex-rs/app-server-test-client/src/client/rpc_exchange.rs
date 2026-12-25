//! Owns matching replies to requests while other messages arrive.

use std::time::Instant;

use anyhow::Context;
use anyhow::Result;
use anyhow::bail;
use codex_app_server_protocol_types::ClientRequest;
use codex_app_server_protocol_types::JSONRPCMessage;
use codex_app_server_protocol_types::JSONRPCNotification;
use codex_app_server_protocol_types::JSONRPCRequest;
use codex_app_server_protocol_types::JSONRPCResponse;
use codex_app_server_protocol_types::RequestId;
use codex_otel::current_span_w3c_trace_context;
use serde::de::DeserializeOwned;
use serde_json::Value;
use tracing::info_span;
use uuid::Uuid;

use super::CodexClient;
use super::RPC_TIMEOUT;

// Match the server transport's queue depth, and leave room for one notification
// at the largest existing per-message limit (64 MiB for WebSocket, 32 MiB for stdio).
pub(super) const MAX_PENDING_NOTIFICATIONS: usize = 128;

pub(super) const MAX_PENDING_NOTIFICATION_WIRE_BYTES: usize = 64 << 20;

impl CodexClient {
    pub(super) fn send_request<T>(
        &mut self,
        request: ClientRequest,
        request_id: RequestId,
        method: &str,
    ) -> Result<T>
    where
        T: DeserializeOwned,
    {
        let request_span = info_span!(
            target: crate::TRACE_TARGET,
            "app_server_test_client.request",
            otel.kind = "client",
            otel.name = method,
            rpc.system = "jsonrpc",
            rpc.method = method,
            rpc.request_id = ?request_id,
        );
        request_span.in_scope(|| {
            self.with_operation_deadline(Instant::now() + RPC_TIMEOUT, |client| {
                client.write_request(&request)?;
                client.wait_for_response(request_id, method)
            })
        })
    }

    fn write_request(&mut self, request: &ClientRequest) -> Result<()> {
        let request_value = serde_json::to_value(request)?;
        let mut request: JSONRPCRequest = serde_json::from_value(request_value)
            .context("client request was not a valid JSON-RPC request")?;
        request.trace = current_span_w3c_trace_context();
        let request_json = serde_json::to_string(&request)?;
        if self.wire_dump {
            self.output.lines("> ", &serde_json::to_string_pretty(&request)?)?;
        }
        self.write_payload(&request_json)
    }

    fn wait_for_response<T>(&mut self, request_id: RequestId, method: &str) -> Result<T>
    where
        T: DeserializeOwned,
    {
        loop {
            let (message, wire_bytes) = self.read_jsonrpc_message(/*allow_prompt*/ false)?;

            match message {
                JSONRPCMessage::Response(JSONRPCResponse { id, result }) => {
                    if id == request_id {
                        return serde_json::from_value(result)
                            .with_context(|| format!("{method} response missing payload"));
                    }
                }
                JSONRPCMessage::Error(err) => {
                    if err.id == request_id {
                        bail!("{method} failed: {err:?}");
                    }
                }
                JSONRPCMessage::Notification(notification) => {
                    self.observe_prompt_lifecycle(&notification)?;
                    if self.pending_notifications.len() >= MAX_PENDING_NOTIFICATIONS {
                        bail!(
                            "{method}: pending notification limit of {MAX_PENDING_NOTIFICATIONS} messages exceeded"
                        );
                    }
                    if wire_bytes
                        > MAX_PENDING_NOTIFICATION_WIRE_BYTES - self.pending_notification_wire_bytes
                    {
                        bail!(
                            "{method}: pending notification limit of {MAX_PENDING_NOTIFICATION_WIRE_BYTES} wire bytes exceeded"
                        );
                    }
                    self.pending_notifications
                        .push_back((notification, wire_bytes));
                    self.pending_notification_wire_bytes += wire_bytes;
                }
                JSONRPCMessage::Request(request) => {
                    self.handle_server_request(request, wire_bytes)?;
                }
            }
        }
    }

    pub(super) fn next_notification(&mut self) -> Result<JSONRPCNotification> {
        self.check_operation_deadline()?;
        if let Some((notification, wire_bytes)) = self.pending_notifications.pop_front() {
            self.pending_notification_wire_bytes -= wire_bytes;
            return Ok(notification);
        }

        loop {
            let (message, wire_bytes) = self.read_jsonrpc_message(/*allow_prompt*/ true)?;

            match message {
                JSONRPCMessage::Notification(notification) => {
                    self.observe_prompt_lifecycle(&notification)?;
                    return Ok(notification);
                }
                JSONRPCMessage::Response(_) | JSONRPCMessage::Error(_) => {
                    // No outstanding requests, so ignore stray responses/errors for now.
                    continue;
                }
                JSONRPCMessage::Request(request) => {
                    self.handle_server_request(request, wire_bytes)?;
                }
            }
        }
    }

    fn read_jsonrpc_message(&mut self, allow_prompt: bool) -> Result<(JSONRPCMessage, usize)> {
        loop {
            if allow_prompt {
                self.advance_terminal_prompt()?;
            }
            let poll = allow_prompt
                && self.active_prompt.as_ref().is_some_and(|active| {
                    !active.retired || !self.pending_prompts.is_empty()
                });
            let Some(raw) = self.read_payload(poll)? else {
                continue;
            };
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                continue;
            }

            let parsed: Value =
                serde_json::from_str(trimmed).context("response was not valid JSON-RPC")?;
            if self.wire_dump {
                self.output.lines("< ", &serde_json::to_string_pretty(&parsed)?)?;
            }
            let message: JSONRPCMessage = serde_json::from_value(parsed)
                .context("response was not a valid JSON-RPC message")?;
            return Ok((message, trimmed.len()));
        }
    }

    pub(super) fn request_id(&self) -> RequestId {
        RequestId::String(Uuid::new_v4().to_string())
    }

    pub(super) fn write_jsonrpc_message(&mut self, message: JSONRPCMessage) -> Result<()> {
        let payload = serde_json::to_string(&message)?;
        if let Some(pretty) = wire_diagnostic(&message, self.wire_dump)? {
            self.output.lines("> ", &pretty)?;
        }
        self.write_payload(&payload)
    }
}

// Answer contents never belong in diagnostics, even with explicit wire logging.
fn wire_diagnostic(message: &JSONRPCMessage, enabled: bool) -> Result<Option<String>> {
    if !enabled {
        return Ok(None);
    }
    if let JSONRPCMessage::Response(response) = message
        && response.result.get("answers").is_some()
    {
        return Ok(Some(format!(
            "response {:?}: [user input answers redacted]",
            response.id
        )));
    }
    Ok(Some(serde_json::to_string_pretty(message)?))
}
