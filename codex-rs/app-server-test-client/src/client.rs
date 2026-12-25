//! Client state and the initialize handshake.

use std::collections::VecDeque;
use std::time::Duration;
use std::time::Instant;

use anyhow::Result;
use codex_app_server_protocol_types::ClientInfo;
use codex_app_server_protocol_types::ClientRequest;
use codex_app_server_protocol_types::InitializeCapabilities;
use codex_app_server_protocol_types::InitializeParams;
use codex_app_server_protocol_types::InitializeResponse;
use codex_app_server_protocol_types::JSONRPCMessage;
use codex_app_server_protocol_types::JSONRPCNotification;
use codex_app_server_protocol_types::RequestId;
use codex_app_server_protocol_types::ToolRequestUserInputParams;

use crate::native_io::CommandOutput;
use crate::request_user_input;
use transport::ClientTransport;
pub(crate) use transport::HOLD_TOO_LONG;
use rpc_exchange::MAX_PENDING_NOTIFICATIONS;
use rpc_exchange::MAX_PENDING_NOTIFICATION_WIRE_BYTES;

mod child_shutdown;
mod login;
mod operation_deadline;
mod requests;
mod rpc_exchange;
mod server_requests;
mod transport;
mod turn_stream;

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

}
