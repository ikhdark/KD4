use std::sync::Arc;
use std::sync::LazyLock;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use codex_app_server_protocol_types::JSONRPCErrorError;
use codex_utils_pty::ProcessHandle;
use codex_utils_pty::StdinSendError;
use tokio::sync::OwnedSemaphorePermit;
use tokio::sync::Semaphore;
use tokio::sync::mpsc;
use tokio::sync::oneshot;
use codex_app_server_rpc::error_code::invalid_params;
use codex_app_server_rpc::error_code::invalid_request;

pub(crate) const MAX_PENDING_STDIN_WRITES: usize = 32;
// Decoded application-RPC input that has not yet reached PTY custody. The
// command and process RPCs share this independently bounded staging budget.
const MAX_PENDING_DECODED_STDIN_BYTES: usize = 32 * 1024 * 1024;
static PENDING_DECODED_STDIN: LazyLock<Arc<Semaphore>> =
    LazyLock::new(|| Arc::new(Semaphore::new(MAX_PENDING_DECODED_STDIN_BYTES)));

#[derive(Default)]
pub(crate) struct PendingStdinDelta {
    bytes: Vec<u8>,
    pending: Option<OwnedSemaphorePermit>,
}

pub(crate) struct StdinWriteRequest {
    pub(crate) delta: PendingStdinDelta,
    pub(crate) close_stdin: bool,
    pub(crate) response_tx: Option<oneshot::Sender<Result<(), JSONRPCErrorError>>>,
}

/// Reject unsupported PTY close before admitting any payload from the same RPC.
pub(crate) fn validate_stdin_close(tty: bool, close_stdin: bool) -> Result<(), JSONRPCErrorError> {
    if tty && close_stdin {
        return Err(invalid_request(
            "terminal input cannot be half-closed; pipe EOF is not Ctrl-D",
        ));
    }
    Ok(())
}

pub(crate) fn validate_stdin_delta_length(delta_base64: &str) -> Result<(), JSONRPCErrorError> {
    if delta_base64.len() > codex_utils_pty::MAX_STDIN_CHUNK_BYTES.div_ceil(3) * 4 {
        return Err(invalid_params("stdin chunk exceeds the 4 MiB limit"));
    }
    Ok(())
}

pub(crate) fn decode_stdin_delta(delta_base64: &str) -> Result<PendingStdinDelta, JSONRPCErrorError> {
    validate_stdin_delta_length(delta_base64)?;
    if delta_base64.is_empty() {
        return Ok(PendingStdinDelta::default());
    }
    // Reserve the allocation's upper bound before decoding. Do not suspend in
    // the per-process RPC lane; callers already handle a full write queue.
    let allocation = delta_base64.len().div_ceil(4) * 3;
    let pending = Arc::clone(&*PENDING_DECODED_STDIN)
        .try_acquire_many_owned(allocation as u32)
        .map_err(|_| {
            invalid_request("stdin write queue is full; retry after a pending write completes")
        })?;
    let mut bytes = vec![0; allocation];
    let actual = STANDARD
        .decode_slice(delta_base64, &mut bytes)
        .map_err(|err| invalid_params(format!("invalid deltaBase64: {err}")))?;
    let limit = codex_utils_pty::MAX_STDIN_CHUNK_BYTES;
    if actual > limit {
        return Err(invalid_params(stdin_chunk_too_large(actual, limit)));
    }
    bytes.truncate(actual);
    Ok(PendingStdinDelta {
        bytes,
        pending: Some(pending),
    })
}

fn stdin_chunk_too_large(actual: usize, limit: usize) -> String {
    format!("stdin chunk contains {actual} bytes; limit is {limit} bytes; input was not accepted")
}

pub(crate) fn spawn_stdin_writer(
    session: Arc<ProcessHandle>,
    mut write_rx: mpsc::Receiver<StdinWriteRequest>,
    stream_stdin: bool,
    streaming_disabled_message: &'static str,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        while let Some(StdinWriteRequest {
            delta,
            close_stdin,
            response_tx,
        }) = write_rx.recv().await
        {
            let result = handle_process_write(
                &session,
                stream_stdin,
                delta,
                close_stdin,
                streaming_disabled_message,
            )
            .await;
            if let Some(response_tx) = response_tx {
                let _ = response_tx.send(result);
            }
        }
    })
}

async fn handle_process_write(
    session: &ProcessHandle,
    stream_stdin: bool,
    delta: PendingStdinDelta,
    close_stdin: bool,
    streaming_disabled_message: &'static str,
) -> Result<(), JSONRPCErrorError> {
    if !stream_stdin {
        return Err(invalid_request(streaming_disabled_message));
    }
    {
        let PendingStdinDelta {
            bytes,
            pending: _pending,
        } = delta;
        // Keep the staging charge until PTY custody takes over (or the write
        // fails), but not while waiting to confirm EOF or send the RPC response.
        if !bytes.is_empty() {
            session
                .writer_sender()
                .send(bytes)
                .await
                .map_err(|error| match error {
                    StdinSendError::Closed(_) => invalid_request("stdin is already closed"),
                    StdinSendError::TooLarge { actual, limit, .. } => {
                        invalid_params(stdin_chunk_too_large(actual, limit))
                    }
                })?;
        }
    }
    if close_stdin {
        session
            .close_stdin_ordered()
            .await
            .map_err(|error| invalid_request(error.to_string()))?;
    }
    Ok(())
}
