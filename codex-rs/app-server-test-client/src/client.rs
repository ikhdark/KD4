use std::collections::HashMap;
use std::collections::VecDeque;
use std::time::Duration;
use std::time::Instant;

use anyhow::Context;
use anyhow::Result;
use anyhow::bail;
use codex_app_server_protocol_types::AccountLoginCompletedNotification;
use codex_app_server_protocol_types::ClientInfo;
use codex_app_server_protocol_types::ClientRequest;
use codex_app_server_protocol_types::GetAccountRateLimitsResponse;
use codex_app_server_protocol_types::InitializeCapabilities;
use codex_app_server_protocol_types::InitializeParams;
use codex_app_server_protocol_types::InitializeResponse;
use codex_app_server_protocol_types::JSONRPCMessage;
use codex_app_server_protocol_types::JSONRPCNotification;
use codex_app_server_protocol_types::JSONRPCRequest;
use codex_app_server_protocol_types::JSONRPCResponse;
use codex_app_server_protocol_types::LoginAccountResponse;
use codex_app_server_protocol_types::ModelListParams;
use codex_app_server_protocol_types::ModelListResponse;
use codex_app_server_protocol_types::RequestId;
use codex_app_server_protocol_types::ServerNotification;
use codex_app_server_protocol_types::ThreadDecrementElicitationParams;
use codex_app_server_protocol_types::ThreadDecrementElicitationResponse;
use codex_app_server_protocol_types::ThreadIncrementElicitationParams;
use codex_app_server_protocol_types::ThreadIncrementElicitationResponse;
use codex_app_server_protocol_types::ThreadItem;
use codex_app_server_protocol_types::ThreadListParams;
use codex_app_server_protocol_types::ThreadListResponse;
use codex_app_server_protocol_types::ThreadResumeParams;
use codex_app_server_protocol_types::ThreadResumeResponse;
use codex_app_server_protocol_types::ThreadStartParams;
use codex_app_server_protocol_types::ThreadStartResponse;
use codex_app_server_protocol_types::ToolRequestUserInputParams;
use codex_app_server_protocol_types::TurnStartParams;
use codex_app_server_protocol_types::TurnStartResponse;
use codex_app_server_protocol_types::TurnStatus;
use codex_otel::current_span_w3c_trace_context;
use serde::de::DeserializeOwned;
use serde_json::Value;
use tracing::info_span;
use uuid::Uuid;

use crate::native_io::CommandOutput;
use crate::native_io::WriteWorker;
use crate::request_user_input;
use transport::ClientTransport;

mod server_requests;
mod transport;

const NOTIFICATIONS_TO_OPT_OUT: &[&str] = &[
    // Raw command/exec output is distinct from item/commandExecution/outputDelta,
    // which stream_turn uses for live turn output.
    "command/exec/outputDelta",
    "item/agentMessage/delta",
    "item/plan/delta",
    "item/reasoning/summaryTextDelta",
    "item/reasoning/textDelta",
];
const RPC_TIMEOUT: Duration = Duration::from_secs(30);
// Match the server transport's queue depth, and leave room for one notification
// at the largest existing per-message limit (64 MiB for WebSocket, 32 MiB for stdio).
const MAX_PENDING_NOTIFICATIONS: usize = 128;
const MAX_PENDING_NOTIFICATION_WIRE_BYTES: usize = 64 << 20;
// Retain bounded evidence for de-duplication, not for rendering deltas.
const MAX_STREAMED_OUTPUT_ITEMS: usize = 128;
const MAX_STREAMED_OUTPUT_PREFIX_BYTES: usize = 64 << 20;

struct PendingTerminalPrompt {
    request_id: RequestId,
    params: ToolRequestUserInputParams,
    wire_bytes: usize,
}

struct ActiveTerminalPrompt {
    request_id: RequestId,
    wire_bytes: usize,
    thread_id: String,
    turn_id: String,
    prompt: request_user_input::Prompt,
    retired: bool,
}

pub(super) struct CodexClient {
    transport: ClientTransport,
    shutdown_grace: Duration,
    pub(super) shutdown_deadline: Option<Instant>,
    operation_deadline: Option<Instant>,
    noninteractive: bool,
    pub(super) observe_only: bool,
    pub(super) output: CommandOutput,
    pending_prompts: VecDeque<PendingTerminalPrompt>,
    pending_prompt_wire_bytes: usize,
    active_prompt: Option<ActiveTerminalPrompt>,
    pub(super) wire_dump: bool,
    pending_notifications: VecDeque<(JSONRPCNotification, usize)>,
    pending_notification_wire_bytes: usize,
    command_approval_count: usize,
}

impl CodexClient {
    pub(super) fn initialize(&mut self) -> Result<InitializeResponse> {
        self.initialize_with_experimental_api(/*experimental_api*/ true)
    }

    pub(super) fn initialize_with_experimental_api(
        &mut self,
        experimental_api: bool,
    ) -> Result<InitializeResponse> {
        self.initialize_with_notifications(experimental_api, NOTIFICATIONS_TO_OPT_OUT)
    }

    pub(super) fn initialize_with_notifications(
        &mut self,
        experimental_api: bool,
        notifications_to_opt_out: &[&str],
    ) -> Result<InitializeResponse> {
        let request_id = self.request_id();
        let request = ClientRequest::Initialize {
            request_id: request_id.clone(),
            params: InitializeParams {
                client_info: ClientInfo {
                    name: "codex-toy-app-server".to_string(),
                    title: Some("Codex Toy App Server".to_string()),
                    version: env!("CARGO_PKG_VERSION").to_string(),
                },
                capabilities: Some(InitializeCapabilities {
                    experimental_api,
                    request_attestation: false,
                    opt_out_notification_methods: (!notifications_to_opt_out.is_empty()).then(
                        || notifications_to_opt_out.iter().map(|method| (*method).to_string()).collect(),
                    ),
                    mcp_server_openai_form_elicitation: false,
                    file_change_effects: false,
                    stdio_reattach: false,
                }),
            },
        };

        self.with_operation_deadline(Instant::now() + RPC_TIMEOUT, |client| {
            let response: InitializeResponse =
                client.send_request(request, request_id, "initialize")?;
            // Complete the initialize handshake within the same IO budget.
            client.write_jsonrpc_message(JSONRPCMessage::Notification(JSONRPCNotification {
                method: "initialized".to_string(),
                params: None,
            }))?;
            Ok(response)
        })
    }

    pub(super) fn thread_start(&mut self, params: ThreadStartParams) -> Result<ThreadStartResponse> {
        if params
            .dynamic_tools
            .as_ref()
            .is_some_and(|tools| !tools.is_empty())
        {
            let warning = "dynamic tools are registered only; this client does not execute dynamic tool calls";
            if let Some(deadline) = self.operation_deadline
                && self.noninteractive
            {
                WriteWorker::new(std::io::stderr(), 1)
                    .write(format!("{warning}\n").into_bytes(), deadline)
                    .context("write dynamic tool registration warning")?;
            } else {
                eprintln!("{warning}");
            }
        }
        let request_id = self.request_id();
        let request = ClientRequest::ThreadStart {
            request_id: request_id.clone(),
            params,
        };

        self.send_request(request, request_id, "thread/start")
    }

    pub(super) fn thread_resume(&mut self, params: ThreadResumeParams) -> Result<ThreadResumeResponse> {
        let request_id = self.request_id();
        let request = ClientRequest::ThreadResume {
            request_id: request_id.clone(),
            params,
        };

        self.send_request(request, request_id, "thread/resume")
    }

    pub(super) fn turn_start(&mut self, params: TurnStartParams) -> Result<TurnStartResponse> {
        let request_id = self.request_id();
        let request = ClientRequest::TurnStart {
            request_id: request_id.clone(),
            params,
        };

        self.send_request(request, request_id, "turn/start")
    }

    pub(super) fn login_account_chatgpt(&mut self) -> Result<LoginAccountResponse> {
        let request_id = self.request_id();
        let request = ClientRequest::LoginAccount {
            request_id: request_id.clone(),
            params: codex_app_server_protocol_types::LoginAccountParams::Chatgpt {
                app_brand: None,
                codex_streamlined_login: false,
                use_hosted_login_success_page: false,
            },
        };

        self.send_request(request, request_id, "account/login/start")
    }

    pub(super) fn login_account_chatgpt_device_code(&mut self) -> Result<LoginAccountResponse> {
        let request_id = self.request_id();
        let request = ClientRequest::LoginAccount {
            request_id: request_id.clone(),
            params: codex_app_server_protocol_types::LoginAccountParams::ChatgptDeviceCode,
        };

        self.send_request(request, request_id, "account/login/start")
    }

    pub(super) fn get_account_rate_limits(&mut self) -> Result<GetAccountRateLimitsResponse> {
        let request_id = self.request_id();
        let request = ClientRequest::GetAccountRateLimits {
            request_id: request_id.clone(),
            params: None,
        };

        self.send_request(request, request_id, "account/rateLimits/read")
    }

    pub(super) fn model_list(&mut self, params: ModelListParams) -> Result<ModelListResponse> {
        let request_id = self.request_id();
        let request = ClientRequest::ModelList {
            request_id: request_id.clone(),
            params,
        };

        self.send_request(request, request_id, "model/list")
    }

    pub(super) fn thread_list(&mut self, params: ThreadListParams) -> Result<ThreadListResponse> {
        let request_id = self.request_id();
        let request = ClientRequest::ThreadList {
            request_id: request_id.clone(),
            params,
        };

        self.send_request(request, request_id, "thread/list")
    }

    pub(super) fn thread_increment_elicitation(
        &mut self,
        params: ThreadIncrementElicitationParams,
    ) -> Result<ThreadIncrementElicitationResponse> {
        let request_id = self.request_id();
        let request = ClientRequest::ThreadIncrementElicitation {
            request_id: request_id.clone(),
            params,
        };

        self.send_request(request, request_id, "thread/incrementElicitation")
    }

    pub(super) fn thread_decrement_elicitation(
        &mut self,
        params: ThreadDecrementElicitationParams,
    ) -> Result<ThreadDecrementElicitationResponse> {
        let request_id = self.request_id();
        let request = ClientRequest::ThreadDecrementElicitation {
            request_id: request_id.clone(),
            params,
        };

        self.send_request(request, request_id, "thread/decrementElicitation")
    }

    pub(super) fn wait_for_account_login_completion(
        &mut self,
        expected_login_id: &str,
    ) -> Result<AccountLoginCompletedNotification> {
        loop {
            let notification = self.next_notification()?;

            if let Ok(server_notification) = ServerNotification::try_from(notification) {
                match server_notification {
                    ServerNotification::AccountLoginCompleted(completion) => {
                        if completion.login_id.as_deref() == Some(expected_login_id) {
                            return Ok(completion);
                        }

                        self.output.line(format_args!(
                            "[ignoring account/login/completed for unexpected login_id: {:?}]",
                            completion.login_id
                        ))?;
                    }
                    ServerNotification::AccountRateLimitsUpdated(snapshot) => {
                        self.output.line(format_args!("< accountRateLimitsUpdated notification: {snapshot:?}"))?;
                    }
                    _ => {}
                }
            }
        }
    }

    pub(super) fn stream_turn(&mut self, thread_id: &str, turn_id: &str) -> Result<()> {
        let mut streamed_output = HashMap::<String, Option<String>>::new();
        let mut prefix_bytes = 0;
        loop {
            let notification = self.next_notification()?;

            let Ok(server_notification) = ServerNotification::try_from(notification) else {
                continue;
            };

            match server_notification {
                ServerNotification::ThreadStarted(payload) => {
                    if payload.thread.id == thread_id {
                        self.output.line(format_args!("< thread/started: {}", payload.thread.id))?;
                    }
                }
                ServerNotification::TurnStarted(payload) => {
                    if payload.thread_id == thread_id && payload.turn.id == turn_id {
                        self.output.line(format_args!("< turn/started notification: {:?}", payload.turn.status))?;
                    }
                }
                ServerNotification::AgentMessageDelta(delta) => {
                    if delta.thread_id != thread_id || delta.turn_id != turn_id {
                        continue;
                    }
                    self.output.write(format_args!("{}", delta.delta))?;
                }
                ServerNotification::CommandExecutionOutputDelta(delta) => {
                    if delta.thread_id != thread_id || delta.turn_id != turn_id || delta.delta.is_empty() {
                        continue;
                    }
                    self.output.write(format_args!("{}", delta.delta))?;
                    if streamed_output.len() >= MAX_STREAMED_OUTPUT_ITEMS
                        && !streamed_output.contains_key(&delta.item_id)
                    {
                        continue;
                    }
                    let prefix = streamed_output.entry(delta.item_id).or_insert_with(|| Some(String::new()));
                    if let Some(text) = prefix.as_mut() {
                        if delta.delta.len() <= MAX_STREAMED_OUTPUT_PREFIX_BYTES - prefix_bytes {
                            text.push_str(&delta.delta);
                            prefix_bytes += delta.delta.len();
                        } else {
                            prefix_bytes -= text.len();
                            *prefix = None;
                        }
                    }
                }
                ServerNotification::TerminalInteraction(delta) => {
                    if delta.thread_id != thread_id || delta.turn_id != turn_id {
                        continue;
                    }
                    self.output.line(format_args!("[stdin sent: {}]", delta.stdin))?;
                }
                ServerNotification::ItemStarted(payload) => {
                    if payload.thread_id != thread_id || payload.turn_id != turn_id {
                        continue;
                    }
                    self.output.line(format_args!("\n< item started: {}", payload.item.id()))?;
                }
                ServerNotification::ItemCompleted(payload) => {
                    if payload.thread_id != thread_id || payload.turn_id != turn_id {
                        continue;
                    }
                    if let ThreadItem::CommandExecution { id, aggregated_output, .. } = &payload.item {
                        let streamed = streamed_output.remove(id);
                        if let Some(Some(prefix)) = &streamed {
                            prefix_bytes -= prefix.len();
                        }
                        if let Some(output) = aggregated_output {
                            let remainder = match streamed.as_ref() {
                                Some(Some(prefix)) if prefix.starts_with(output.as_str()) => "",
                                Some(Some(prefix)) => {
                                    // Independently decoded/merged output is not always a prefix.
                                    // Keep the aggregate if overlap cannot be proved.
                                    output.strip_prefix(prefix.as_str()).unwrap_or(output)
                                }
                                _ => output.as_str(),
                            };
                            self.output.line(format_args!("{remainder}"))?;
                        }
                    } else if let ThreadItem::AgentMessage { text, .. } = &payload.item {
                        self.output.line(format_args!("{text}"))?;
                    }
                    self.output.line(format_args!("< item completed: {}", payload.item.id()))?;
                }
                ServerNotification::TurnCompleted(payload) => {
                    if payload.thread_id == thread_id && payload.turn.id == turn_id {
                        self.output.line(format_args!("\n< turn/completed notification: {:?}", payload.turn.status))?;
                        if payload.turn.status == TurnStatus::Failed
                            && let Some(error) = payload.turn.error.as_ref()
                        {
                            self.output.line(format_args!("[turn error] {}", error.message))?;
                        }
                        if payload.turn.status != TurnStatus::Completed {
                            bail!(
                                "turn {turn_id} ended with {:?}: {}",
                                payload.turn.status,
                                payload.turn.error.as_ref()
                                    .map(|error| error.message.as_str())
                                    .unwrap_or("no error details")
                            );
                        }
                        break;
                    }
                }
                ServerNotification::McpToolCallProgress(payload) => {
                    if payload.thread_id != thread_id || payload.turn_id != turn_id {
                        continue;
                    }
                    self.output.line(format_args!("< MCP tool progress: {}", payload.message))?;
                }
                _ => {
                    if self.wire_dump {
                        self.output.line(format_args!("[UNKNOWN SERVER NOTIFICATION] {server_notification:?}"))?;
                    }
                }
            }
        }

        Ok(())
    }

    pub(super) fn stream_notifications_forever(&mut self) -> Result<()> {
        self.wire_dump = true;
        loop {
            let _ = self.next_notification()?;
        }
    }

    fn send_request<T>(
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

    fn next_notification(&mut self) -> Result<JSONRPCNotification> {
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

    fn request_id(&self) -> RequestId {
        RequestId::String(Uuid::new_v4().to_string())
    }

    fn write_jsonrpc_message(&mut self, message: JSONRPCMessage) -> Result<()> {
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
