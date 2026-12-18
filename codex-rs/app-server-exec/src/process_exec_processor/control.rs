//! Controls for an admitted process. Closing a connection detaches the control senders
//! without releasing the process handle before terminal delivery.

use super::ConnectionProcessHandle;
use super::ProcessControl;
use super::ProcessControlRequest;
use super::ProcessExecRequestProcessor;
use crate::native_process::terminal_size_from_protocol;
use crate::stdin::StdinWriteRequest;
use crate::stdin::validate_stdin_close;
use codex_app_server_protocol_types::ClientResponsePayload;
use codex_app_server_protocol_types::JSONRPCErrorError;
use codex_app_server_protocol_types::ProcessKillParams;
use codex_app_server_protocol_types::ProcessKillResponse;
use codex_app_server_protocol_types::ProcessResizePtyParams;
use codex_app_server_protocol_types::ProcessResizePtyResponse;
use codex_app_server_protocol_types::ProcessWriteStdinParams;
use codex_app_server_protocol_types::ProcessWriteStdinResponse;
use codex_app_server_rpc::connection_rpc_gate::ConnectionRpcGate;
use codex_app_server_rpc::error_code::invalid_params;
use codex_app_server_rpc::error_code::invalid_request;
use codex_app_server_rpc::outgoing_message::ConnectionId;
use codex_app_server_rpc::outgoing_message::ConnectionRequestId;
use std::sync::Arc;
use tokio::sync::mpsc;
use tokio::sync::oneshot;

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
        if params.delta_base64.is_none() && !params.close_stdin {
            return Err(invalid_params(
                "process/writeStdin requires deltaBase64 or closeStdin",
            ));
        }

        if let Some(encoded) = params.delta_base64.as_deref() {
            crate::stdin::validate_stdin_delta_length(encoded)?;
        }

        let process_key = ConnectionProcessHandle {
            connection_id: request_id.connection_id,
            process_handle: params.process_handle,
        };
        let session = self
            .sessions
            .lock()
            .await
            .get(&process_key)
            .and_then(Option::as_ref)
            .cloned()
            .ok_or_else(|| no_active_process_error(&process_key.process_handle))?;
        validate_stdin_close(session.tty, params.close_stdin)?;
        let busy = || invalid_request("process stdin write queue is full; retry after a pending write completes");
        let slot = session.write_slots.try_acquire_owned().map_err(|_| busy())?;
        let write_permit = session.write_tx.try_reserve_owned().map_err(|error| match error {
            mpsc::error::TrySendError::Full(_) => busy(),
            mpsc::error::TrySendError::Closed(_) => process_no_longer_running_error(&process_key.process_handle),
        })?;
        let delta = params.delta_base64.as_deref().map(crate::stdin::decode_stdin_delta).transpose()?.unwrap_or_default();
        let outgoing = Arc::clone(&self.outgoing);
        let cancellation = rpc_gate.cancellation_token();
        // Keep FIFO admission in the process lane, then transfer the potentially
        // backpressured acknowledgement to the existing connection task owner.
        drop(rpc_gate.spawn_with_commit(|| {
            let (response_tx, response_rx) = oneshot::channel();
            write_permit.send(StdinWriteRequest {
                delta,
                close_stdin: params.close_stdin,
                response_tx: Some(response_tx),
            });
            Ok::<_, JSONRPCErrorError>(async move {
                // Waiting response deliveries count against the same finite limit.
                let _slot = slot;
                let result = tokio::select! {
                    biased;
                    _ = cancellation.cancelled() => return,
                    result = response_rx => result.unwrap_or_else(|_| {
                        Err(process_no_longer_running_error(&process_key.process_handle))
                    }),
                };
                tokio::select! {
                    biased;
                    _ = cancellation.cancelled() => {},
                    _ = async {
                        match result {
                            Ok(()) => outgoing.send_response(request_id, ProcessWriteStdinResponse {}).await,
                            Err(error) => outgoing.send_error(request_id, error).await,
                        }
                    } => {},
                }
            })
        })?.ok_or_else(|| invalid_request("connection is closed"))?);
        Ok(())
    }

    async fn kill(
        &self,
        request_id: ConnectionRequestId,
        params: ProcessKillParams,
    ) -> Result<ProcessKillResponse, JSONRPCErrorError> {
        self.send_control(
            request_id.connection_id,
            params.process_handle,
            ProcessControl::Kill,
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
            ProcessControl::Resize {
                size: terminal_size_from_protocol(params.size.into_inner(), "process")?,
            },
        )
        .await?;
        Ok(ProcessResizePtyResponse {})
    }

    async fn close_connection_processes(&self, connection_id: ConnectionId) {
        let shutdowns = {
            let mut sessions = self.sessions.lock().await;
            let controls = sessions.connection_values_mut(connection_id).filter_map(Option::take);
            futures::future::join_all(controls.map(|control| async move {
                let _ = control
                    .control_tx
                    .send(ProcessControlRequest {
                        control: ProcessControl::Kill,
                        response_tx: None,
                    })
                    .await;
            }))
        };
        shutdowns.await;
    }

    async fn send_control(
        &self,
        connection_id: ConnectionId,
        process_handle: String,
        control: ProcessControl,
    ) -> Result<(), JSONRPCErrorError> {
        let process_key = ConnectionProcessHandle {
            connection_id,
            process_handle,
        };
        let session = self
            .sessions
            .lock()
            .await
            .get(&process_key)
            .and_then(Option::as_ref)
            .cloned()
            .ok_or_else(|| no_active_process_error(&process_key.process_handle))?;
        let (response_tx, response_rx) = oneshot::channel();
        session
            .control_tx
            .send(ProcessControlRequest {
                control,
                response_tx: Some(response_tx),
            })
            .await
            .map_err(|_| process_no_longer_running_error(&process_key.process_handle))?;
        response_rx
            .await
            .map_err(|_| process_no_longer_running_error(&process_key.process_handle))?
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
