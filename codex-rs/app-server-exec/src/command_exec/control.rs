//! Controls for an admitted command. The run task alone releases its process ID.

use crate::controls::Control;
use super::CommandExecManager;
use super::ConnectionProcessId;
use super::InternalProcessId;
use crate::native_process::terminal_size_from_protocol;
use crate::stdin::StdinInput;
use codex_app_server_protocol_types::CommandExecResizeParams;
use codex_app_server_protocol_types::CommandExecResizeResponse;
use codex_app_server_protocol_types::CommandExecTerminateParams;
use codex_app_server_protocol_types::CommandExecTerminateResponse;
use codex_app_server_protocol_types::CommandExecWriteParams;
use codex_app_server_protocol_types::CommandExecWriteResponse;
use codex_app_server_protocol_types::JSONRPCErrorError;
use codex_app_server_rpc::connection_rpc_gate::ConnectionRpcGate;
use codex_app_server_rpc::error_code::invalid_request;
use codex_app_server_rpc::outgoing_message::ConnectionId;
use codex_app_server_rpc::outgoing_message::ConnectionRequestId;
use codex_app_server_rpc::outgoing_message::OutgoingMessageSender;
use std::sync::Arc;

impl CommandExecManager {
    pub(crate) async fn write_with_gate(
        &self,
        outgoing: Arc<OutgoingMessageSender>,
        request_id: ConnectionRequestId,
        params: CommandExecWriteParams,
        rpc_gate: &ConnectionRpcGate,
    ) -> Result<(), JSONRPCErrorError> {
        let input = StdinInput::validate(
            params.delta_base64.as_deref(), params.close_stdin, "command/exec/write",
        )?;

        let target_process_id = ConnectionProcessId {
            connection_id: request_id.connection_id,
            process_id: InternalProcessId::Client(params.process_id),
        };
        let session = self
            .sessions
            .lock()
            .await
            .active(&target_process_id)
            .cloned()
            .ok_or_else(|| {
                invalid_request(format!(
                    "no active command/exec for process id {}",
                    target_process_id.process_id.error_repr(),
                ))
            })?;
        session.stdin.submit(
            input, rpc_gate, outgoing, request_id, CommandExecWriteResponse {}, "command/exec",
            move || command_no_longer_running_error(&target_process_id.process_id),
        )
    }

    pub(crate) async fn terminate(
        &self,
        request_id: ConnectionRequestId,
        params: CommandExecTerminateParams,
    ) -> Result<CommandExecTerminateResponse, JSONRPCErrorError> {
        let target_process_id = ConnectionProcessId {
            connection_id: request_id.connection_id,
            process_id: InternalProcessId::Client(params.process_id),
        };
        self.send_control(target_process_id, Control::Terminate)
            .await?;
        Ok(CommandExecTerminateResponse {})
    }

    pub(crate) async fn resize(
        &self,
        request_id: ConnectionRequestId,
        params: CommandExecResizeParams,
    ) -> Result<CommandExecResizeResponse, JSONRPCErrorError> {
        let target_process_id = ConnectionProcessId {
            connection_id: request_id.connection_id,
            process_id: InternalProcessId::Client(params.process_id),
        };
        self.send_control(
            target_process_id,
            Control::Resize {
                size: terminal_size_from_protocol(params.size.into_inner(), "command/exec")?,
            },
        )
        .await?;
        Ok(CommandExecResizeResponse {})
    }

    pub(crate) async fn connection_closed(&self, connection_id: ConnectionId) {
        let controls: Vec<_> = self
            .sessions
            .lock()
            .await
            .detach_controls(connection_id)
            .collect();

        for control in controls {
            control.disconnect().await;
        }
    }

    async fn send_control(
        &self,
        process_id: ConnectionProcessId,
        control: Control,
    ) -> Result<(), JSONRPCErrorError> {
        let session = {
            self.sessions
                .lock()
                .await
                .active(&process_id)
                .cloned()
                .ok_or_else(|| {
                    invalid_request(format!(
                        "no active command/exec for process id {}",
                        process_id.process_id.error_repr(),
                    ))
                })?
        };
        session.send(control, || command_no_longer_running_error(&process_id.process_id)).await
    }
}

fn command_no_longer_running_error(process_id: &InternalProcessId) -> JSONRPCErrorError {
    invalid_request(format!(
        "command/exec {} is no longer running",
        process_id.error_repr(),
    ))
}
