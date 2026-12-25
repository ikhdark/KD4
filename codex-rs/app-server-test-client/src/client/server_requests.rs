use anyhow::Result;
use codex_app_server_protocol_types::CommandExecutionApprovalDecision;
use codex_app_server_protocol_types::CommandExecutionRequestApprovalParams;
use codex_app_server_protocol_types::CommandExecutionRequestApprovalResponse;
use codex_app_server_protocol_types::DynamicToolCallOutputContentItem;
use codex_app_server_protocol_types::DynamicToolCallResponse;
use codex_app_server_protocol_types::FileChangeApprovalDecision;
use codex_app_server_protocol_types::FileChangeRequestApprovalParams;
use codex_app_server_protocol_types::FileChangeRequestApprovalResponse;
use codex_app_server_protocol_types::INVALID_PARAMS_ERROR_CODE;
use codex_app_server_protocol_types::INVALID_REQUEST_ERROR_CODE;
use codex_app_server_protocol_types::JSONRPCError;
use codex_app_server_protocol_types::JSONRPCErrorError;
use codex_app_server_protocol_types::JSONRPCMessage;
use codex_app_server_protocol_types::JSONRPCNotification;
use codex_app_server_protocol_types::JSONRPCRequest;
use codex_app_server_protocol_types::JSONRPCResponse;
use codex_app_server_protocol_types::METHOD_NOT_FOUND_ERROR_CODE;
use codex_app_server_protocol_types::McpServerElicitationAction;
use codex_app_server_protocol_types::McpServerElicitationRequestResponse;
use codex_app_server_protocol_types::RequestId;
use codex_app_server_protocol_types::ServerRequest;
use serde::Serialize;
use serde_json::Value;

use super::ActiveTerminalPrompt;
use super::CodexClient;
use super::MAX_PENDING_NOTIFICATIONS;
use super::MAX_PENDING_NOTIFICATION_WIRE_BYTES;
use super::PendingTerminalPrompt;
use crate::request_user_input;

const UNSUPPORTED_SERVER_REQUEST: &str = "unsupported server request method";

impl CodexClient {
    pub(super) fn handle_server_request(&mut self, request: JSONRPCRequest, wire_bytes: usize) -> Result<()> {
        // An observer must not settle another client's request, even with an
        // error or decline. Do this before parsing typed request parameters.
        if self.observe_only {
            return self.output.line(format_args!(
                "< observing server request {}; not sending a response",
                request.method
            ));
        }
        let request_id = request.id.clone();
        let method = request.method.clone();
        let server_request = match ServerRequest::try_from(request) {
            Ok(request) => request,
            Err(_) if ServerRequest::is_known_method(&method) => {
                return self.reject_server_request(request_id, INVALID_PARAMS_ERROR_CODE, "invalid server request parameters");
            }
            Err(_) => {
                return self.reject_server_request(request_id, METHOD_NOT_FOUND_ERROR_CODE, UNSUPPORTED_SERVER_REQUEST);
            }
        };

        match server_request {
            ServerRequest::CommandExecutionRequestApproval { request_id, params } => {
                self.handle_command_execution_request_approval(request_id, params)
            }
            ServerRequest::FileChangeRequestApproval { request_id, params } => {
                self.decline_file_change_request(request_id, params)
            }
            ServerRequest::ToolRequestUserInput { request_id, params } => {
                if self.noninteractive {
                    return self.reject_server_request(
                        request_id, INVALID_REQUEST_ERROR_CODE, "finite commands do not accept terminal user input",
                    );
                }
                if self.active_prompt.as_ref().is_some_and(|active| active.request_id == request_id)
                    || self.pending_prompts.iter().any(|pending| pending.request_id == request_id)
                {
                    return Ok(());
                }
                if self.pending_prompts.len() >= MAX_PENDING_NOTIFICATIONS
                    || wire_bytes > MAX_PENDING_NOTIFICATION_WIRE_BYTES - self.pending_prompt_wire_bytes
                {
                    return self.reject_server_request(request_id, -32000, "terminal question queue full");
                }
                // RPC deadlines apply even in interactive mode. Defer the
                // terminal read until the RPC and older notifications settle.
                self.pending_prompt_wire_bytes += wire_bytes;
                self.pending_prompts.push_back(PendingTerminalPrompt { request_id, params, wire_bytes });
                Ok(())
            }
            ServerRequest::DynamicToolCall { request_id, .. } => {
                self.send_server_request_response(
                    request_id,
                    &DynamicToolCallResponse {
                        success: false,
                        content_items: vec![DynamicToolCallOutputContentItem::InputText {
                            text: "This client only registers dynamic tools; the tool was not executed.".to_string(),
                        }],
                    },
                )
            }
            ServerRequest::McpServerElicitationRequest { request_id, .. } => {
                self.send_server_request_response(
                    request_id,
                    &McpServerElicitationRequestResponse {
                        action: McpServerElicitationAction::Decline,
                        content: None,
                        meta: None,
                    },
                )
            }
            _ => self.reject_server_request(request_id, METHOD_NOT_FOUND_ERROR_CODE, UNSUPPORTED_SERVER_REQUEST),
        }
    }

    fn reject_server_request(&mut self, id: RequestId, code: i64, message: &str) -> Result<()> {
        self.write_jsonrpc_message(JSONRPCMessage::Error(JSONRPCError {
            id,
            error: JSONRPCErrorError { code, data: None, message: message.to_string() },
        }))
    }

    pub(super) fn advance_terminal_prompt(&mut self) -> Result<()> {
        if let Some(active) = self.active_prompt.as_ref() {
            let Some(response) = active.prompt.poll() else {
                return Ok(());
            };
            let Some(active) = self.active_prompt.take() else {
                return Ok(());
            };
            self.pending_prompt_wire_bytes -= active.wire_bytes;
            if !active.retired {
                match response {
                    Ok(response) => self.send_server_request_response(active.request_id, &response)?,
                    Err(error)
                        if error.downcast_ref::<std::io::Error>().is_some_and(|error| {
                            error.kind() == std::io::ErrorKind::Interrupted
                        }) =>
                    {
                        return Err(error);
                    }
                    Err(error) => self.reject_server_request(active.request_id, INVALID_REQUEST_ERROR_CODE, &error.to_string())?,
                }
            }
        }
        while let Some(PendingTerminalPrompt { request_id, params, wire_bytes }) = self.pending_prompts.pop_front() {
            let thread_id = params.thread_id.clone();
            let turn_id = params.turn_id.clone();
            match request_user_input::Prompt::start(params) {
                Ok(prompt) => {
                    self.active_prompt = Some(ActiveTerminalPrompt {
                        request_id, thread_id, turn_id, wire_bytes, prompt, retired: false,
                    });
                    break;
                }
                Err(error) => {
                    self.pending_prompt_wire_bytes -= wire_bytes;
                    self.reject_server_request(request_id, INVALID_REQUEST_ERROR_CODE, &error.to_string())?;
                }
            }
        }
        Ok(())
    }

    pub(super) fn observe_prompt_lifecycle(&mut self, notification: &JSONRPCNotification) -> Result<()> {
        if self.active_prompt.is_none() && self.pending_prompts.is_empty() {
            return Ok(());
        }
        // Inspect only lifecycle identities; do not clone an entire turn/item payload.
        let Some(params) = notification.params.as_ref() else { return Ok(()) };
        let thread_id = params.get("threadId").and_then(Value::as_str);
        let request_id: Option<RequestId> = match notification.method.as_str() {
            "serverRequest/resolved" => params.get("requestId").cloned()
                .and_then(|value| serde_json::from_value(value).ok()),
            "turn/completed" | "thread/closed" => None,
            _ => return Ok(()),
        };
        let turn_id = params.pointer("/turn/id").and_then(Value::as_str);
        let retired = |id: &RequestId, thread: &str, turn: &str| {
            thread_id == Some(thread) && match notification.method.as_str() {
                "serverRequest/resolved" => request_id.as_ref() == Some(id),
                "turn/completed" => turn_id == Some(turn),
                "thread/closed" => true,
                _ => false,
            }
        };

        let mut retired_wire_bytes = 0;
        self.pending_prompts.retain(|pending| {
            let retired = retired(&pending.request_id, &pending.params.thread_id, &pending.params.turn_id);
            if retired {
                retired_wire_bytes += pending.wire_bytes;
            }
            !retired
        });
        self.pending_prompt_wire_bytes -= retired_wire_bytes;
        if let Some(active) = self.active_prompt.as_mut()
            && !active.retired
            && retired(&active.request_id, &active.thread_id, &active.turn_id)
        {
            active.retired = true;
            active.prompt.cancel();
            self.output.line(format_args!("\n[terminal question closed; any pending input will be discarded]"))?;
        }
        Ok(())
    }

    fn handle_command_execution_request_approval(
        &mut self,
        request_id: RequestId,
        params: CommandExecutionRequestApprovalParams,
    ) -> Result<()> {
        let CommandExecutionRequestApprovalParams {
            thread_id,
            turn_id,
            item_id,
            started_at_ms: _,
            approval_id,
            reason,
            network_approval_context,
            command,
            cwd,
            command_actions,
            additional_permissions,
            proposed_execpolicy_amendment,
            proposed_network_policy_amendments,
            available_decisions,
        } = params;

        self.output.line(format_args!(
            "\n< commandExecution approval requested for thread {thread_id}, turn {turn_id}, item {item_id}, approval {}",
            approval_id.as_deref().unwrap_or("<none>")
        ))?;
        self.command_approval_count += 1;
        if let Some(reason) = reason.as_deref() {
            self.output.line(format_args!("< reason: {reason}"))?;
        }
        if let Some(network_approval_context) = network_approval_context.as_ref() {
            self.output.line(format_args!("< network approval context: {network_approval_context:?}"))?;
        }
        if let Some(available_decisions) = available_decisions.as_ref() {
            self.output.line(format_args!("< available decisions: {available_decisions:?}"))?;
        }
        if let Some(command) = command.as_deref() {
            self.output.line(format_args!("< command: {command}"))?;
        }
        if let Some(cwd) = cwd.as_ref() {
            self.output.line(format_args!("< cwd: {cwd}"))?;
        }
        if let Some(command_actions) = command_actions.as_ref()
            && !command_actions.is_empty()
        {
            self.output.line(format_args!("< command actions: {command_actions:?}"))?;
        }
        if let Some(additional_permissions) = additional_permissions.as_ref() {
            self.output.line(format_args!("< additional permissions: {additional_permissions:?}"))?;
        }
        if let Some(execpolicy_amendment) = proposed_execpolicy_amendment.as_ref() {
            self.output.line(format_args!("< proposed execpolicy amendment: {execpolicy_amendment:?}"))?;
        }
        if let Some(network_policy_amendments) = proposed_network_policy_amendments.as_ref() {
            self.output.line(format_args!("< proposed network policy amendments: {network_policy_amendments:?}"))?;
        }

        let Some(decision) = test_client_command_approval(available_decisions.as_deref()) else {
            // A JSON-RPC error would settle the shared approval as a denial.
            // With no offered denial, leave another eligible client to decide.
            return self.output.line(format_args!(
                "< commandExecution request for item {item_id} offers no denial; left unanswered"
            ));
        };
        let response = CommandExecutionRequestApprovalResponse {
            decision: decision.clone(),
        };
        self.send_server_request_response(request_id, &response)?;
        self.output.line(format_args!(
            "< commandExecution decision for approval #{} on item {item_id}: {:?}",
            self.command_approval_count, decision
        ))?;
        Ok(())
    }

    fn decline_file_change_request(
        &mut self,
        request_id: RequestId,
        params: FileChangeRequestApprovalParams,
    ) -> Result<()> {
        let FileChangeRequestApprovalParams {
            thread_id,
            turn_id,
            item_id,
            started_at_ms: _,
            reason,
            grant_root,
        } = params;

        self.output.line(format_args!(
            "\n< fileChange approval requested for thread {thread_id}, turn {turn_id}, item {item_id}"
        ))?;
        if let Some(reason) = reason.as_deref() {
            self.output.line(format_args!("< reason: {reason}"))?;
        }
        if let Some(grant_root) = grant_root.as_deref() {
            self.output.line(format_args!("< grant root: {}", grant_root.display()))?;
        }

        let response = FileChangeRequestApprovalResponse {
            decision: FileChangeApprovalDecision::Decline,
        };
        self.send_server_request_response(request_id, &response)?;
        self.output.line(format_args!("< declined fileChange request for item {item_id}"))?;
        Ok(())
    }

    fn send_server_request_response<T>(&mut self, request_id: RequestId, response: &T) -> Result<()>
    where
        T: Serialize,
    {
        let message = JSONRPCMessage::Response(JSONRPCResponse {
            id: request_id,
            result: serde_json::to_value(response)?,
        });
        self.write_jsonrpc_message(message)
    }
}

fn test_client_command_approval(
    offered: Option<&[CommandExecutionApprovalDecision]>,
) -> Option<CommandExecutionApprovalDecision> {
    use CommandExecutionApprovalDecision::{Cancel, Decline};

    match offered {
        None => Some(Decline),
        Some(offered) if offered.contains(&Decline) => Some(Decline),
        Some(offered) if offered.contains(&Cancel) => Some(Cancel),
        Some(_) => None,
    }
}
