//! Drain command pipes and relay deltas, retaining the undelivered suffix for the reply.

use std::sync::Arc;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use codex_app_server_protocol_types::CommandExecOutputDeltaNotification;
use codex_app_server_protocol_types::CommandExecOutputStream;
use codex_app_server_protocol_types::ServerNotification;
use codex_app_server_rpc::outgoing_message::ConnectionId;
use codex_app_server_rpc::outgoing_message::OutgoingMessageSender;
use codex_app_server_rpc::outgoing_message::RESOURCE_DELIVERY_TIMEOUT;
use tokio::sync::OwnedSemaphorePermit;
use tokio::sync::Semaphore;
use tokio::sync::mpsc;
use tokio::sync::oneshot;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use crate::output::OUTPUT_CHUNK_SIZE_HINT;
use crate::output::OutputByteCap;
use crate::output::coalesce_output_batch;

const OUTPUT_DELIVERY_MAX_QUEUED_BYTES: usize = 256 * 1024;
const OUTPUT_DELIVERY_QUEUE_ITEMS: usize = 256;
const OUTPUT_DELIVERY_EVENT_OVERHEAD_BYTES: usize = 1024;

pub(super) struct SpawnProcessOutputParams {
    pub(super) process_id: Option<String>,
    pub(super) output_rx: mpsc::Receiver<Vec<u8>>,
    pub(super) stdio_timeout_rx: watch::Receiver<bool>,
    pub(super) abandon_capture: CancellationToken,
    pub(super) delivery_relay: Option<OutputDeliveryRelay>,
    pub(super) stream: CommandExecOutputStream,
    pub(super) stream_output: bool,
    pub(super) output_bytes_cap: Option<usize>,
}

pub(super) struct CapturedOutput {
    pub(super) bytes: Vec<u8>,
    pub(super) cap_reached: bool,
    pub(super) drain_timed_out: bool,
    pub(super) reached_eof: bool,
}

#[derive(Clone)]
pub(super) struct OutputDeliveryRelay {
    tx: mpsc::Sender<QueuedOutputDelivery>,
    byte_budget: Arc<Semaphore>,
    capacity_changed: Arc<tokio::sync::Notify>,
    settlement: watch::Sender<Option<tokio::time::Instant>>,
    stop_admission: CancellationToken,
}

struct QueuedOutputDelivery {
    notification: CommandExecOutputDeltaNotification,
    _byte_permit: OwnedSemaphorePermit,
}

#[derive(Default)]
pub(super) struct UndeliveredOutput {
    pub(super) stdout: Vec<u8>,
    pub(super) stderr: Vec<u8>,
    pub(super) stdout_cap_reached: bool,
    pub(super) stderr_cap_reached: bool,
}

impl UndeliveredOutput {

    fn append(&mut self, stream: CommandExecOutputStream, bytes: &[u8]) {
        match stream {
            CommandExecOutputStream::Stdout => self.stdout.extend_from_slice(bytes),
            CommandExecOutputStream::Stderr => self.stderr.extend_from_slice(bytes),
        }
    }

    pub(super) fn append_tail(&mut self, tail: Self) {
        self.stdout_cap_reached |= tail.stdout_cap_reached;
        self.stderr_cap_reached |= tail.stderr_cap_reached;
        if self.stdout.is_empty() { self.stdout = tail.stdout; } else { self.stdout.extend(tail.stdout); }
        if self.stderr.is_empty() { self.stderr = tail.stderr; } else { self.stderr.extend(tail.stderr); }
    }
}

#[expect(
    clippy::expect_used,
    reason = "Queued deltas are encoded internally with the same base64 engine"
)]
pub(super) fn spawn_output_delivery_relay(
    outgoing: Arc<OutgoingMessageSender>,
    connection_id: ConnectionId,
    cancellation: CancellationToken,
) -> (
    OutputDeliveryRelay,
    tokio::task::JoinHandle<UndeliveredOutput>,
    oneshot::Receiver<()>,
) {
    let (tx, mut rx) = mpsc::channel::<QueuedOutputDelivery>(OUTPUT_DELIVERY_QUEUE_ITEMS);
    let (settlement, mut settlement_rx) = watch::channel(None);
    let (settled_tx, settled_rx) = oneshot::channel();
    let stop_admission = CancellationToken::new();
    let capacity_changed = Arc::new(tokio::sync::Notify::new());
    let relay = OutputDeliveryRelay {
        tx,
        byte_budget: Arc::new(Semaphore::new(OUTPUT_DELIVERY_MAX_QUEUED_BYTES)),
        capacity_changed: Arc::clone(&capacity_changed),
        settlement,
        stop_admission: stop_admission.clone(),
    };
    let handle = tokio::spawn(async move {
        let mut undelivered = UndeliveredOutput::default();
        let mut delivery_failed = false;
        let mut last_admitted = None;
        loop {
            let queued = tokio::select! {
                biased;
                _ = stop_admission.cancelled(), if !rx.is_closed() => {
                    rx.close();
                    continue;
                }
                queued = rx.recv() => match queued {
                    Some(queued) => queued,
                    None => break,
                },
            };
            if !delivery_failed {
                let delivery = outgoing.send_server_notification_with_publication_fence(
                        connection_id,
                        ServerNotification::CommandExecOutputDelta(queued.notification.clone()),
                        &cancellation,
                    );
                tokio::pin!(delivery);
                let admitted = loop {
                    let deadline = *settlement_rx.borrow_and_update();
                    tokio::select! {
                        biased;
                        _ = stop_admission.cancelled(), if !rx.is_closed() => {
                            rx.close();
                        }
                        _ = async {
                            if let Some(deadline) = deadline {
                                tokio::time::sleep_until(deadline).await;
                            } else {
                                std::future::pending::<()>().await;
                            }
                        } => break None,
                        result = &mut delivery => break result,
                        changed = settlement_rx.changed(), if deadline.is_none() => {
                            if changed.is_err() {
                                // All producers are gone; queued work still has
                                // the ordinary per-send bound when no exit was signalled.
                                break delivery.await;
                            }
                        }
                    }
                };
                if let Some(fence) = admitted {
                    last_admitted = Some(fence);
                } else {
                    delivery_failed = true;
                }
            }
            if delivery_failed {
                // Publish terminal failure through the existing channel owner.
                // Already-admitted chunks drain in order; later collectors keep
                // raw bytes instead of another Base64 queue round trip.
                rx.close();
                let bytes = STANDARD
                    .decode(&queued.notification.delta_base64)
                    .expect("command output base64 is generated internally");
                undelivered.append(queued.notification.stream, &bytes);
            }
            // After a delivery failure retain every later chunk in order. A
            // successful relay admission alone is not a delivered delta.
            drop(queued);
            capacity_changed.notify_waiters();
        }
        // The embedded event owner processes admissions serially. Only the
        // newest receipt is needed, including when that notification was filtered.
        if let Some(fence) = last_admitted {
            let deadline = (*settlement_rx.borrow())
                .unwrap_or_else(|| tokio::time::Instant::now() + RESOURCE_DELIVERY_TIMEOUT);
            let published = tokio::select! {
                biased;
                result = tokio::time::timeout_at(deadline, fence.wait()) => matches!(result, Ok(true)),
                _ = cancellation.cancelled() => false,
            };
            if !published {
                // Enqueued bytes may still publish; returning them as fallback
                // or sending a terminal reply now would duplicate or reorder them.
                tracing::warn!(
                    target: "codex_app_server_exec::command_exec",
                    ?connection_id, "command/exec output publication fence failed");
                outgoing.fail_connection_delivery(connection_id).await;
            }
        }
        let _ = settled_tx.send(());
        undelivered
    });
    (relay, handle, settled_rx)
}

impl OutputDeliveryRelay {
    pub(super) fn seal(&self) {
        self.begin_settlement();
        self.stop_admission.cancel();
    }

    pub(super) fn begin_settlement(&self) {
        self.settlement.send_if_modified(|deadline| {
            if deadline.is_some() { return false; }
            *deadline = Some(tokio::time::Instant::now() + codex_app_server_rpc::outgoing_message::RESOURCE_DELIVERY_TIMEOUT);
            true
        });
    }

    fn enqueue(
        &self,
        notification: CommandExecOutputDeltaNotification,
        accounted_payload_bytes: usize,
    ) -> Result<(), ()> {
        if self.stop_admission.is_cancelled()
            || accounted_payload_bytes > OUTPUT_DELIVERY_MAX_QUEUED_BYTES
        {
            return Err(());
        }
        let accounted_payload_bytes: u32 = accounted_payload_bytes.try_into().map_err(|_| ())?;
        // Collectors spool on temporary congestion, never wait on transport
        // admission while they own pipe draining.
        let permit = Arc::clone(&self.byte_budget)
            .try_acquire_many_owned(accounted_payload_bytes)
            .map_err(|_| ())?;
        self.tx
            .try_send(QueuedOutputDelivery {
                notification,
                _byte_permit: permit,
            })
            .map_err(|_| ())
    }
}

fn accounted_output_delivery_bytes(delta_base64: &str, process_id: &str) -> usize {
    delta_base64
        .len()
        .saturating_add(process_id.len())
        .saturating_add(OUTPUT_DELIVERY_EVENT_OVERHEAD_BYTES)
}

pub(super) fn spawn_process_output(
    params: SpawnProcessOutputParams,
) -> tokio::task::JoinHandle<CapturedOutput> {
    let SpawnProcessOutputParams {
        process_id,
        mut output_rx,
        mut stdio_timeout_rx,
        abandon_capture,
        mut delivery_relay,
        stream,
        mut stream_output,
        output_bytes_cap,
    } = params;
    tokio::spawn(async move {
        let mut buffer: Vec<u8> = Vec::new();
        // The spool shares the command's cumulative capture cap. Explicitly
        // uncapped commands retain their existing unlimited-capture policy.
        let mut delivered_prefix = 0_usize;
        let mut pending_cap_signal = false;
        let capacity_changed = delivery_relay.as_ref()
            .map(|relay| Arc::clone(&relay.capacity_changed)).unwrap_or_default();
        let mut cap = OutputByteCap::new(output_bytes_cap);
        let mut drain_timed_out = false;
        let mut capture_abandoned = false;
        // Every loop exit decides whether the pipe reached EOF.
        let reached_eof;
        loop {
            if !capture_abandoned && abandon_capture.is_cancelled() {
                // The exceptional terminal error has no output suffix. Keep
                // draining the native pipes without spooling further output.
                capture_abandoned = true;
                delivery_relay = None;
                stream_output = false;
                buffer = Vec::new();
                delivered_prefix = 0;
            }
            if delivery_relay.as_ref().is_some_and(|relay| relay.tx.is_closed()) {
                delivery_relay = None;
                stream_output = false;
            }
            let capacity_ready = Arc::clone(&capacity_changed).notified_owned();
            tokio::pin!(capacity_ready);
            capacity_ready.as_mut().enable();
            if !drain_timed_out
                && *stdio_timeout_rx.borrow()
                && (!output_rx.is_closed() || !output_rx.is_empty())
            {
                // Stop new admission at the deadline, but retain the finite
                // queued suffix through the same byte-cap and delivery path.
                drain_timed_out = true;
                output_rx.close();
                tracing::debug!(
                    target: "codex_app_server_exec::command_exec",
                    ?stream,
                    queued_chunks = output_rx.len(),
                    "command/exec output drain deadline"
                );
            }
            if stream_output && (delivered_prefix < buffer.len() || pending_cap_signal)
                && let (Some(relay), Some(process_id)) = (delivery_relay.as_ref(), process_id.as_ref())
            {
                let end = delivered_prefix.saturating_add(OUTPUT_CHUNK_SIZE_HINT).min(buffer.len());
                let encoded_len = (end - delivered_prefix).div_ceil(3).saturating_mul(4);
                let accounted = encoded_len.saturating_add(process_id.len())
                    .saturating_add(OUTPUT_DELIVERY_EVENT_OVERHEAD_BYTES);
                // Do not encode the same blocked suffix on every pipe read.
                if accounted <= relay.byte_budget.available_permits() && relay.tx.capacity() > 0 {
                    let delta_base64 = STANDARD.encode(&buffer[delivered_prefix..end]);
                    if relay.enqueue(CommandExecOutputDeltaNotification {
                        process_id: process_id.clone(), stream, delta_base64,
                        cap_reached: pending_cap_signal && end == buffer.len(),
                    }, accounted).is_ok() {
                        delivered_prefix = end;
                        if end == buffer.len() {
                            buffer.clear();
                            delivered_prefix = 0;
                            pending_cap_signal = false;
                        } else if delivered_prefix >= buffer.len() - delivered_prefix {
                            // Amortized compaction bounds consumed-prefix retention
                            // by the pending suffix rather than total process output.
                            buffer.drain(..delivered_prefix);
                            delivered_prefix = 0;
                        }
                        continue;
                    }
                }
                if accounted > OUTPUT_DELIVERY_MAX_QUEUED_BYTES || relay.byte_budget.is_closed() || relay.tx.is_closed() {
                    delivery_relay = None;
                    stream_output = false;
                }
            }
            let chunk = tokio::select! {
                _ = abandon_capture.cancelled(), if !capture_abandoned => continue,
                _ = &mut capacity_ready, if stream_output && (delivered_prefix < buffer.len() || pending_cap_signal) => continue,
                chunk = output_rx.recv() => match chunk {
                    Some(chunk) => chunk,
                    None => { reached_eof = !drain_timed_out; break; },
                },
                _ = stdio_timeout_rx.wait_for(|&v| v),
                    if !drain_timed_out && (!output_rx.is_closed() || !output_rx.is_empty()) => continue,
            };
            // Once excess is observed, drain a bounded batch without copying
            // bytes the cap can never retain. Equality alone is not truncation.
            let discard = capture_abandoned || cap.truncated();
            let chunk = coalesce_output_batch(chunk, &mut output_rx, discard);
            if discard { continue; }
            let (capped_chunk, cap_reached) = cap.accept(&chunk);
            if let (true, Some(process_id)) = (stream_output, process_id.as_ref()) {
                if capped_chunk.is_empty() && !cap_reached {
                    continue;
                }
                if delivered_prefix < buffer.len() || pending_cap_signal {
                    buffer.extend_from_slice(capped_chunk);
                    pending_cap_signal |= cap_reached;
                    continue;
                }
                let delta_base64 = STANDARD.encode(capped_chunk);
                let accounted_payload_bytes =
                    accounted_output_delivery_bytes(&delta_base64, process_id);
                if let Some(relay) = delivery_relay.as_ref()
                    && relay
                        .enqueue(
                            CommandExecOutputDeltaNotification {
                                process_id: process_id.clone(),
                                stream,
                                delta_base64,
                                cap_reached,
                            },
                            accounted_payload_bytes,
                        )
                        .is_err()
                {
                    buffer.extend_from_slice(capped_chunk);
                    pending_cap_signal |= cap_reached;
                    if accounted_payload_bytes > OUTPUT_DELIVERY_MAX_QUEUED_BYTES || relay.byte_budget.is_closed() || relay.tx.is_closed() {
                        delivery_relay = None;
                        stream_output = false;
                    }
                }
            } else if !stream_output {
                buffer.extend_from_slice(capped_chunk);
            }
        }
        if delivered_prefix > 0 {
            buffer.drain(..delivered_prefix);
        }
        CapturedOutput {
            bytes: buffer,
            cap_reached: cap.truncated(),
            drain_timed_out,
            reached_eof,
        }
    })
}
