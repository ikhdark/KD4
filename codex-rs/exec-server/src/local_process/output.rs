use std::sync::Arc;
use std::time::Duration;

use codex_utils_pty::ProcessHandle;
use tokio::sync::Notify;

use super::Inner;
use super::LocalProcess;
use super::ProcessEntry;
use super::ProcessStartIdentity;
use super::RETAINED_OUTPUT_BYTES_PER_PROCESS;
use super::maybe_emit_closed;
use crate::ExecProcessEvent;
use crate::ExecServerError;
use crate::ProcessId;
use crate::error::invalid_params;
use crate::error::invalid_request;
use crate::protocol::ExecOutputStream;
use crate::protocol::ProcessCaptureGap;
use crate::protocol::ProcessOutputChunk;
use crate::protocol::ProcessOutputGap;
use crate::protocol::ReadResponse;

// Keep replay metadata bounded independently of the advertised payload budget.
const RETAINED_OUTPUT_CHUNKS_PER_PROCESS: usize = 4096;

#[derive(Clone)]
pub(super) struct RetainedOutputChunk {
    seq: u64,
    event: Arc<ExecProcessEvent>,
}

impl RetainedOutputChunk {
    fn bytes(&self) -> &[u8] {
        let ExecProcessEvent::Output(output) = self.event.as_ref() else {
            unreachable!("retained output contains only output events");
        };
        &output.chunk.0
    }
}

impl LocalProcess {
    pub(super) async fn exec_read_bound(
        &self,
        process_id: &ProcessId,
        identity: &ProcessStartIdentity,
        after_seq: Option<u64>,
        max_bytes: Option<usize>,
        wait_ms: Option<u64>,
    ) -> Result<ReadResponse, ExecServerError> {
        let after_seq = after_seq.unwrap_or(0);
        let unbounded = max_bytes.is_none();
        let max_bytes = max_bytes.unwrap_or(usize::MAX);
        let wait = Duration::from_millis(wait_ms.unwrap_or(0));
        let deadline = tokio::time::Instant::now() + wait;

        loop {
            let (mut response, output_notify, chunks) = {
                let process_map = self.inner.processes.lock().await;
                let process = process_map.get(process_id).ok_or_else(|| {
                    invalid_request(format!("unknown process id {process_id}"))
                })?;
                if !identity.matches(process) {
                    return Err(invalid_request(
                        "process handle has expired or was replaced".into(),
                    ));
                }
                let ProcessEntry::Running(process) = process else {
                    return Err(invalid_request(format!("process id {process_id} is starting")));
                };
                if after_seq >= process.next_seq {
                    return Err(invalid_params(format!(
                        "afterSeq {after_seq} exceeds the last available sequence {} for process {}",
                        process.next_seq - 1,
                        process_id
                    )));
                }

                let mut chunks = Vec::new();
                let mut total_bytes = 0;
                let mut next_seq = process.next_seq;
                let start = process
                    .output
                    .partition_point(|chunk| chunk.seq <= after_seq);
                for retained in process.output.range(start..) {
                    let chunk_len = retained.bytes().len();
                    if !chunks.is_empty() && total_bytes + chunk_len > max_bytes {
                        break;
                    }
                    total_bytes += chunk_len;
                    chunks.push(retained.clone());
                    next_seq = retained.seq + 1;
                    if total_bytes >= max_bytes {
                        break;
                    }
                }
                if unbounded {
                    next_seq = process.next_seq;
                }
                let capture_incomplete = process
                    .capture_gaps
                    .iter()
                    .copied()
                    .filter(|gap| gap.seq > after_seq && gap.seq < next_seq)
                    .collect::<Vec<_>>();
                let through_seq = capture_incomplete
                    .last()
                    .map_or(process.last_evicted_seq, |gap| gap.seq.max(process.last_evicted_seq));
                (
                    ReadResponse {
                        chunks: Vec::new(),
                        next_seq,
                        exited: process.exit_code.is_some(),
                        exit_code: process.exit_code,
                        closed: process.retirement_started && process.exit_code.is_some(),
                        failure: process.failure.clone(),
                        output_gap: (after_seq < through_seq).then_some(ProcessOutputGap {
                            through_seq,
                            exit_seq: process.exit_seq,
                            evicted_through_seq: (!capture_incomplete.is_empty())
                                .then_some(process.last_evicted_seq),
                            capture_incomplete,
                        }),
                        sandbox_denied: process.sandbox_denied,
                    },
                    // Register before releasing the state lock: notify_waiters does
                    // not retain a permit for a future created after the update.
                    Arc::clone(&process.output_notify).notified_owned(),
                    chunks,
                )
            };
            // Retain an immutable sequence-consistent snapshot under the map
            // lock; copy payload bytes only after unrelated process controls can run.
            response.chunks = chunks.into_iter().map(|retained| {
                let ExecProcessEvent::Output(output) = Arc::unwrap_or_clone(retained.event) else {
                    unreachable!("retained output contains only output events");
                };
                output
            }).collect();


            let has_new_terminal_event =
                response.exited && after_seq < response.next_seq.saturating_sub(1);
            if !response.chunks.is_empty()
                || response.output_gap.is_some()
                || response.closed
                || response.failure.is_some()
                || has_new_terminal_event
                || tokio::time::Instant::now() >= deadline
            {
                return Ok(response);
            }

            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return Ok(response);
            }
            let _ = tokio::time::timeout(remaining, output_notify).await;
        }
    }
}

pub(super) async fn stream_output(
    process_id: ProcessId,
    stream: ExecOutputStream,
    mut receiver: tokio::sync::mpsc::Receiver<Vec<u8>>,
    inner: Arc<Inner>,
    output_notify: Arc<Notify>,
    session: Arc<ProcessHandle>,
) {
    while let Some(chunk) = receiver.recv().await {
        let chunk_bytes = chunk.len();
        {
            let mut processes = inner.processes.lock().await;
            let Some(entry) = processes.get_mut(&process_id) else {
                break;
            };
            let ProcessEntry::Running(process) = entry else {
                break;
            };
            if !Arc::ptr_eq(&session, &process.session) {
                return;
            }
            let seq = process.next_seq;
            process.next_seq += 1;
            let event = Arc::new(ExecProcessEvent::Output(ProcessOutputChunk {
                seq, stream, chunk: chunk.into(),
            }));
            process.retained_bytes += chunk_bytes;
            process.output.push_back(RetainedOutputChunk {
                seq,
                event: Arc::clone(&event),
            });
            while process.retained_bytes > RETAINED_OUTPUT_BYTES_PER_PROCESS
                || process.output.len() > RETAINED_OUTPUT_CHUNKS_PER_PROCESS
            {
                let Some(evicted) = process.output.pop_front() else {
                    break;
                };
                // A capture-loss marker may already declare a later hole; front
                // eviction must never move the declared gap backwards past it.
                process.last_evicted_seq = process.last_evicted_seq.max(evicted.seq);
                process.retained_bytes = process.retained_bytes.saturating_sub(evicted.bytes().len());
            }
            let _ = process.wake_tx.send(seq);
            process
                .events
                .publish_shared(event);
        }
        output_notify.notify_waiters();
    }

    finish_output_stream(process_id, stream, inner, &session).await;
}

async fn finish_output_stream(
    process_id: ProcessId,
    stream: ExecOutputStream,
    inner: Arc<Inner>,
    session: &Arc<ProcessHandle>,
) {
    let gap = {
        let mut processes = inner.processes.lock().await;
        let Some(ProcessEntry::Running(process)) = processes.get_mut(&process_id) else {
            return;
        };
        if !Arc::ptr_eq(session, &process.session) {
            return;
        }
        let capture = session.output_capture();
        let complete = match stream {
            ExecOutputStream::Stdout => capture.stdout_complete(),
            ExecOutputStream::Stderr => capture.stderr_complete(),
            // Both terminal receivers report `Pty`, and one is a placeholder
            // that closes at spawn while the terminal is still producing output.
            // Judge the shared capture only once the last receiver has drained.
            ExecOutputStream::Pty => process.open_streams > 1 || capture.complete(),
        };
        let mut gap = None;
        if !complete {
            // Capture loss has an ordered position of its own, even if no
            // bytes were received. Reuse the existing live/read gap contract.
            let through_seq = process.next_seq;
            process.next_seq += 1;
            // At most one position per stream. Retain it independently so
            // reconnect/lag recovery neither discards earlier retained bytes
            // nor mistakes missing producer EOF for an evicted prefix.
            process.capture_gaps.push(ProcessCaptureGap { seq: through_seq, stream });
            process.events.publish(ExecProcessEvent::OutputGap {
                through_seq,
                capture_incomplete: Some(stream),
            });
            let _ = process.wake_tx.send(through_seq);
            gap = Some(Arc::clone(&process.output_notify));
        }
        if process.open_streams > 0 {
            process.open_streams -= 1;
        }
        gap
    };
    if let Some(output_notify) = gap {
        // Remote sessions publish strictly in sequence order. Without this
        // notification every later event, including close, waits forever
        // behind a sequence that was never sent.
        output_notify.notify_waiters();
    }

    maybe_emit_closed(process_id, inner, session, false).await;
}
