use super::LOG_TARGET;
use super::StdioConnectionState;
use super::StdioReaderEnd;
use crate::transport::ControlReserveSender;
use crate::transport::IngressFailure;
use crate::transport::MalformedRpc;
use crate::transport::TransportEvent;
use crate::transport::count_ingress_message_bytes;
use crate::transport::enqueue_incoming_message_with_admission;
use crate::transport::enqueue_request_rejection;
use crate::transport::inspect_malformed_rpc;
use crate::transport::reject_malformed_rpc;
use crate::transport::request_id_from_start;
use crate::outgoing_message::QueuedOutgoingMessage;
use codex_app_server_protocol_types::INVALID_REQUEST_ERROR_CODE;
use codex_app_server_protocol_types::InitializeParams;
use codex_app_server_protocol_types::JSONRPCErrorError;
use codex_app_server_protocol_types::JSONRPCMessage;
use codex_app_server_protocol_types::JSONRPCRequest;
use codex_app_server_protocol_types::RequestId;
use serde::Deserialize;
use std::io::BufRead;
use std::io::Read;
use std::io::Result as IoResult;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use tokio::sync::Semaphore;
use tokio::sync::mpsc;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tokio_util::task::AbortOnDropHandle;
use tracing::debug;
use tracing::warn;

// Bound allocation before JSON parsing and request-queue admission can run.
// No request may be larger than 16 MiB anyway; the rest is room for replies.
const MAX_STDIN_LINE_BYTES: usize = 32 * 1024 * 1024;
const STDIN_READ_AHEAD: usize = 1;
const STDIN_INLINE_JSON_BYTES: usize = 64 * 1024;
// Each offloaded job owns at most one MAX_STDIN_LINE_BYTES input. Acquire
// before spawning and keep the slot even if the awaiting connection cancels.
static STDIN_JSON_JOBS: Semaphore = Semaphore::const_new(2);

/// One newline-terminated piece of stdin. The next line is readable either way.
enum StdinLine {
    Text(String),
    Unreadable {
        request_id: Option<RequestId>,
        problem: String,
    },
}

pub(super) struct StdinLines {
    receiver: mpsc::Receiver<IoResult<StdinLine>>,
    normal_eof: Arc<AtomicBool>,
}

pub(super) fn spawn_stdin_line_reader() -> IoResult<StdinLines> {
    // Tokio's stdin reader uses an uncancellable blocking read that runtime shutdown waits for.
    // Keep that read on a detached OS thread so closing the async receiver lets this transport and
    // its runtime finish even when the client deliberately leaves stdin open.
    // One queued line plus the native reader's current line bounds staging to
    // two frames, rather than CHANNEL_CAPACITY potentially maximum-size messages.
    let (line_tx, line_rx) = mpsc::channel(STDIN_READ_AHEAD);
    let normal_eof = Arc::new(AtomicBool::new(false));
    let reader_eof = Arc::clone(&normal_eof);
    std::thread::Builder::new()
        .name("codex-app-server-stdin".to_string())
        .spawn(move || {
            let stdin = std::io::stdin();
            read_stdin_lines(stdin.lock(), line_tx, &reader_eof);
        })?;
    Ok(StdinLines {
        receiver: line_rx,
        normal_eof,
    })
}

fn read_stdin_lines(
    mut stdin: impl BufRead,
    line_tx: mpsc::Sender<IoResult<StdinLine>>,
    normal_eof: &AtomicBool,
) {
    let mut complete_frames = true;
    loop {
        let mut bytes = Vec::new();
        // Read at most one byte beyond the cap, even if the peer never sends a newline.
        match stdin
            .by_ref()
            .take(MAX_STDIN_LINE_BYTES as u64 + 1)
            .read_until(b'\n', &mut bytes)
        {
            Ok(0) => {
                normal_eof.store(complete_frames, Ordering::Release);
                break;
            }
            Ok(length) if length > MAX_STDIN_LINE_BYTES && bytes.last() != Some(&b'\n') => {
                complete_frames = false;
                let request_id = request_id_from_start(&bytes);
                drop(bytes);
                let line = match stdin.skip_until(b'\n') {
                    Ok(_) => Ok(StdinLine::Unreadable {
                        request_id,
                        problem: format!(
                            "Message exceeds the {MAX_STDIN_LINE_BYTES}-byte limit and was not read"
                        ),
                    }),
                    Err(error) => Err(error),
                };
                let failed = line.is_err();
                if line_tx.blocking_send(line).is_err() || failed {
                    break;
                }
            }
            Ok(_) => {
                // Keep handling a final, unterminated line as before, but do
                // not certify it as a normally framed transport drain.
                complete_frames &= bytes.last() == Some(&b'\n');
                while matches!(bytes.last(), Some(b'\n' | b'\r')) {
                    bytes.pop();
                }
                let line = match String::from_utf8(bytes) {
                    Ok(line) => StdinLine::Text(line),
                    Err(error) => {
                        complete_frames = false;
                        StdinLine::Unreadable {
                            problem: format!("Message is not valid UTF-8: {}", error.utf8_error()),
                            request_id: request_id_from_start(error.as_bytes()),
                        }
                    }
                };
                if line_tx.blocking_send(Ok(line)).is_err() {
                    break;
                }
            }
            Err(error) => {
                let _ = line_tx.blocking_send(Err(error));
                break;
            }
        }
    }
}

pub(super) fn spawn_stdio_reader(
    mut stdin_lines: StdinLines,
    mut initialize_client_name_tx: Option<oneshot::Sender<String>>,
    transport_event_tx_for_reader: ControlReserveSender<TransportEvent>,
    writer_tx_for_reader: mpsc::Sender<QueuedOutgoingMessage>,
    cancellation_for_reader: CancellationToken,
    state: Arc<StdioConnectionState>,
    mut discard_until_initialize: bool,
) -> JoinHandle<StdioReaderEnd> {
    tokio::spawn(async move {
        // The writer exits when its channel closes, so keep the channel open
        // until this reader ends.
        let _writer_open = writer_tx_for_reader;
        let connection_id = state.connection_id;
        let mut faulted = false;
        let mut normal_eof = false;
        let mut error = None;
        loop {
            let line = tokio::select! {
                _ = cancellation_for_reader.cancelled() => break,
                line = stdin_lines.receiver.recv() => line,
            };
            match line {
                Some(Ok(line)) => {
                    let line = match line {
                        StdinLine::Text(line) => line,
                        StdinLine::Unreadable { .. } if discard_until_initialize => continue,
                        StdinLine::Unreadable {
                            request_id,
                            problem,
                        } => {
                            faulted = true;
                            warn!(target: LOG_TARGET, ?connection_id, "unreadable stdio line: {problem}");
                            let rejected = match request_id {
                                Some(request_id) => enqueue_request_rejection(
                                    &transport_event_tx_for_reader,
                                    connection_id,
                                    request_id,
                                    JSONRPCErrorError {
                                        code: INVALID_REQUEST_ERROR_CODE,
                                        message: problem,
                                        data: None,
                                    },
                                ),
                                None => Err(IngressFailure::InvalidFrame),
                            };
                            if let Err(failure) = rejected
                                && state.ends_ingress(failure)
                            {
                                break;
                            }
                            continue;
                        }
                    };
                    let prepared = tokio::select! {
                        biased;
                        _ = cancellation_for_reader.cancelled() => break,
                        prepared = prepare_stdio_frame(line) => prepared,
                    };
                    if cancellation_for_reader.is_cancelled() {
                        break;
                    }
                    let (message, bytes, client_name) = match prepared {
                        // Old frames can still be buffered in the native pipe after
                        // ingress saturation. Only a new initialize starts a generation.
                        Ok(ref frame)
                            if discard_until_initialize
                                && !matches!(
                                    frame,
                                    PreparedStdioFrame::Message {
                                        message: JSONRPCMessage::Request(request),
                                        ..
                                    } if request.method == "initialize"
                                ) =>
                        {
                            continue;
                        }
                        Ok(PreparedStdioFrame::Message {
                            message,
                            bytes,
                            client_name,
                        }) => (message, bytes, client_name),
                        Ok(PreparedStdioFrame::Separator) => {
                            faulted = true;
                            // Empty separators do not have an RPC caller.
                            continue;
                        }
                        Ok(PreparedStdioFrame::Malformed(malformed)) => {
                            faulted = true;
                            match reject_malformed_rpc(
                                &transport_event_tx_for_reader,
                                connection_id,
                                malformed,
                            ) {
                                Err(failure) if state.ends_ingress(failure) => break,
                                Ok(()) | Err(_) => continue,
                            }
                        }
                        Err(err) => {
                            error = Some(std::io::Error::new(
                                err.kind(),
                                format!("stdio JSON preparation failed: {err}"),
                            ));
                            state.transport_ended.store(true, Ordering::Release);
                            break;
                        }
                    };
                    match enqueue_incoming_message_with_admission(
                        &transport_event_tx_for_reader,
                        connection_id,
                        message,
                        bytes,
                    ) {
                        Ok(true) => {
                            if let Some(client_name) = client_name {
                                // Invalid initialize params still go through RPC validation, but
                                // cannot admit buffered requests to the replacement generation.
                                discard_until_initialize = false;
                                if let Some(sender) = initialize_client_name_tx.take() {
                                    let _ = sender.send(client_name);
                                }
                            }
                        }
                        Ok(false) => {}
                        Err(failure) if state.ends_ingress(failure) => break,
                        Err(_) => {}
                    }
                }
                Some(Err(err)) => {
                    error = Some(std::io::Error::new(
                        err.kind(),
                        format!("failed reading stdin: {err}"),
                    ));
                    state.transport_ended.store(true, Ordering::Release);
                    break;
                }
                None => {
                    normal_eof = !faulted
                        && stdin_lines.normal_eof.load(Ordering::Acquire)
                        && !cancellation_for_reader.is_cancelled();
                    state.transport_ended.store(true, Ordering::Release);
                    break;
                }
            }
        }

        cancellation_for_reader.cancel();
        if state.retirement_reason().is_some() {
            // The owner publishes this close once the replacement is registered.
            return StdioReaderEnd {
                stdin_lines: Some(stdin_lines),
                initialize_client_name_tx,
                normal_eof: false,
                error,
            };
        }
        if normal_eof {
            debug!(target: LOG_TARGET, "stdin reader finished (EOF)");
        }
        StdioReaderEnd {
            stdin_lines: None,
            initialize_client_name_tx,
            normal_eof,
            error,
        }
    })
}

enum PreparedStdioFrame {
    Message {
        message: JSONRPCMessage,
        bytes: usize,
        client_name: Option<String>,
    },
    Separator,
    Malformed(MalformedRpc),
}

async fn prepare_stdio_frame(line: String) -> IoResult<PreparedStdioFrame> {
    if line.len() <= STDIN_INLINE_JSON_BYTES {
        return Ok(decode_stdio_frame(&line));
    }

    let slot = STDIN_JSON_JOBS
        .acquire()
        .await
        .map_err(std::io::Error::other)?;
    AbortOnDropHandle::new(tokio::task::spawn_blocking(move || {
        let _slot = slot;
        let prepared = decode_stdio_frame(&line);
        drop(line);
        prepared
    }))
    .await
    .map_err(std::io::Error::other)
}

fn decode_stdio_frame(line: &str) -> PreparedStdioFrame {
    match serde_json::from_str::<JSONRPCMessage>(line) {
        Ok(message) => {
            let bytes = count_ingress_message_bytes(&message);
            let client_name =
                stdio_initialize_params(&message).map(|params| params.client_info.name);
            PreparedStdioFrame::Message {
                message,
                bytes,
                client_name,
            }
        }
        Err(_) if line.trim_matches([' ', '\t', '\r', '\n']).is_empty() => {
            PreparedStdioFrame::Separator
        }
        Err(err) => PreparedStdioFrame::Malformed(inspect_malformed_rpc(line, &err)),
    }
}

fn stdio_initialize_params(message: &JSONRPCMessage) -> Option<InitializeParams> {
    let JSONRPCMessage::Request(JSONRPCRequest { method, params, .. }) = message else {
        return None;
    };
    if method != "initialize" {
        return None;
    }
    InitializeParams::deserialize(params.as_ref()?).ok()
}
