//! Controls for an admitted process. Closing a connection detaches the control senders
//! without releasing the process handle before terminal delivery.

use super::ConnectionProcessHandle;
use crate::controls::Control;
use super::ProcessExecRequestProcessor;
use crate::native_process::terminal_size_from_protocol;
use crate::stdin::StdinInput;
use codex_app_server_protocol_types::ClientResponsePayload;
use codex_app_server_protocol_types::JSONRPCErrorError;
use codex_app_server_protocol_types::ProcessKillParams;
use codex_app_server_protocol_types::ProcessKillResponse;
use codex_app_server_protocol_types::ProcessResizePtyParams;
use codex_app_server_protocol_types::ProcessResizePtyResponse;
use codex_app_server_protocol_types::ProcessWriteStdinParams;
use codex_app_server_protocol_types::ProcessWriteStdinResponse;
use codex_app_server_rpc::connection_rpc_gate::ConnectionRpcGate;
use codex_app_server_rpc::error_code::invalid_request;
use codex_app_server_rpc::outgoing_message::ConnectionId;
use codex_app_server_rpc::outgoing_message::ConnectionRequestId;
use std::sync::Arc;

impl ProcessExecRequestProcessor {
    pub async fn process_write_stdin(
        &self,
        request_id: ConnectionRequestId,
        params: ProcessWriteStdinParams,
        rpc_gate: &ConnectionRpcGate,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        self.write_stdin(request_id, params, rpc_gate)
            .await
            .map(|()| None)
    }

    pub async fn process_resize_pty(
        &self,
        request_id: ConnectionRequestId,
        params: ProcessResizePtyParams,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        self.resize_pty(request_id, params)
            .await
            .map(|response| Some(response.into()))
    }

    pub async fn process_kill(
        &self,
        request_id: ConnectionRequestId,
        params: ProcessKillParams,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        self.kill(request_id, params)
            .await
            .map(|response| Some(response.into()))
    }

    pub async fn connection_closed(&self, connection_id: ConnectionId) {
        self.close_connection_processes(connection_id).await;
    }

    async fn write_stdin(
        &self,
        request_id: ConnectionRequestId,
        params: ProcessWriteStdinParams,
        rpc_gate: &ConnectionRpcGate,
    ) -> Result<(), JSONRPCErrorError> {
        let input = StdinInput::validate(
            params.delta_base64.as_deref(), params.close_stdin, "process/writeStdin",
        )?;

        let process_key = ConnectionProcessHandle {
            connection_id: request_id.connection_id,
            process_handle: params.process_handle,
        };
        let session = self
            .sessions
            .lock()
            .await
            .active(&process_key)
            .cloned()
            .ok_or_else(|| no_active_process_error(&process_key.process_handle))?;
        session.stdin.submit(
            input, rpc_gate, Arc::clone(&self.outgoing), request_id, ProcessWriteStdinResponse {}, "process",
            move || process_no_longer_running_error(&process_key.process_handle),
        )
    }

    async fn kill(
        &self,
        request_id: ConnectionRequestId,
        params: ProcessKillParams,
    ) -> Result<ProcessKillResponse, JSONRPCErrorError> {
        self.send_control(
            request_id.connection_id,
            params.process_handle,
            Control::Terminate,
        )
        .await?;
        Ok(ProcessKillResponse {})
    }

    async fn resize_pty(
        &self,
        request_id: ConnectionRequestId,
        params: ProcessResizePtyParams,
    ) -> Result<ProcessResizePtyResponse, JSONRPCErrorError> {
        self.send_control(
            request_id.connection_id,
            params.process_handle,
            Control::Resize {
                size: terminal_size_from_protocol(params.size.into_inner(), "process")?,
            },
        )
        .await?;
        Ok(ProcessResizePtyResponse {})
    }

    async fn close_connection_processes(&self, connection_id: ConnectionId) {
        let shutdowns = {
            let mut sessions = self.sessions.lock().await;
            let controls = sessions.detach_controls(connection_id);
            futures::future::join_all(controls.map(crate::process_exec_processor::ProcessControls::disconnect))
        };
        shutdowns.await;
    }

    async fn send_control(
        &self,
        connection_id: ConnectionId,
        process_handle: String,
        control: Control,
    ) -> Result<(), JSONRPCErrorError> {
        let process_key = ConnectionProcessHandle {
            connection_id,
            process_handle,
        };
        let session = self
            .sessions
            .lock()
            .await
            .active(&process_key)
            .cloned()
            .ok_or_else(|| no_active_process_error(&process_key.process_handle))?;
        session.send(control, || process_no_longer_running_error(&process_key.process_handle)).await
    }
}

fn no_active_process_error(process_handle: &str) -> JSONRPCErrorError {
    invalid_request(format!(
        "no active process for process handle {process_handle:?}"
    ))
}

fn process_no_longer_running_error(process_handle: &str) -> JSONRPCErrorError {
    invalid_request(format!("process {process_handle:?} is no longer running"))
}
