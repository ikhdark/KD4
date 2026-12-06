//! One executor-side virtual stream after the Noise handshake.
//!
//! The environment loop owns reads and a per-stream task owns writes. They share
//! `NoiseTransport` because its send and receive nonces live in the same value;
//! the mutex is never held across `.await`.

use std::sync::Arc;
use std::sync::Mutex;

use tokio::sync::mpsc;
use tokio::sync::watch;
use tracing::warn;

use crate::ExecServerError;
use crate::connection::CHANNEL_CAPACITY;
use crate::connection::JsonRpcConnection;
use crate::connection::JsonRpcConnectionEvent;
use crate::connection::JsonRpcTransport;
use crate::noise_channel::NoiseTransport;
use crate::noise_relay::NOISE_RELAY_RESET_REASON;
use crate::noise_relay::message_framing::JSONRPC_PROGRESS_TIMEOUT_REASON;
use crate::noise_relay::message_framing::JsonRpcMessageDecoder;
use crate::noise_relay::message_framing::NOISE_RECORD_PLAINTEXT_LEN;
use crate::noise_relay::message_framing::frame_jsonrpc_message;
use crate::noise_relay::ordered_ciphertext::CIPHERTEXT_GAP_TIMEOUT_REASON;
use crate::noise_relay::ordered_ciphertext::OrderedCiphertextFrames;
use crate::noise_relay::take_next_sequence;
use crate::relay::encode_relay_message_frame;
use crate::relay_proto::RelayData;
use crate::relay_proto::RelayMessageFrame;
use crate::server::ConnectionProcessor;
use crate::telemetry::ConnectionTransport;

/// Identifies one completed virtual-stream instance.
///
/// Stream IDs are supplied by the untrusted relay peer and may be reused. The
/// instance ID prevents a delayed writer notification from removing a newer
/// stream that happens to use the same routing ID.
pub(crate) struct ClosedNoiseVirtualStream {
    pub(crate) stream_id: String,
    pub(crate) instance_id: u64,
}

/// One authenticated JSON-RPC stream carried by the executor's physical relay.
///
/// Inbound delivery is intentionally nonblocking. An overloaded or abandoned
/// stream fails independently instead of stalling every stream multiplexed over
/// the same physical websocket.
pub(crate) struct NoiseVirtualStream {
    incoming_tx: mpsc::Sender<JsonRpcConnectionEvent>,
    disconnected_tx: watch::Sender<bool>,
    transport: Arc<Mutex<Option<NoiseTransport>>>,
    inbound_ciphertexts: OrderedCiphertextFrames,
    inbound_decoder: JsonRpcMessageDecoder,
    writer_abort: tokio::task::AbortHandle,
    pub(crate) instance_id: u64,
}

impl Drop for NoiseVirtualStream {
    fn drop(&mut self) {
        // Fence the writer immediately when this routing ID is removed. Frames
        // already queued precede any replacement handshake on the shared FIFO;
        // this writer must never enqueue more frames after that handshake.
        self.writer_abort.abort();
        // A writer already running on another worker can finish a ready send
        // before observing abort. Clearing transport under the enqueue lock
        // also fences those sends before a replacement handshake is queued.
        let _ = self
            .transport
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
    }
}

impl NoiseVirtualStream {
    pub(crate) fn inbound_deadline(&self) -> Option<(tokio::time::Instant, &'static str)> {
        [
            self.inbound_ciphertexts
                .gap_deadline()
                .map(|at| (at, CIPHERTEXT_GAP_TIMEOUT_REASON)),
            self.inbound_decoder
                .progress_deadline()
                .map(|at| (at, JSONRPC_PROGRESS_TIMEOUT_REASON)),
        ]
        .into_iter()
        .flatten()
        .min_by_key(|(at, _)| *at)
    }
    pub(crate) fn disconnect(self, reason: Option<String>) {
        let _ = self.disconnected_tx.send(true);
        let _ = self
            .incoming_tx
            .try_send(JsonRpcConnectionEvent::Disconnected { reason });
    }

    /// Reorder and decrypt one inbound record, then queue complete JSON-RPC messages.
    /// This must stay nonblocking because all virtual streams share the read loop.
    pub(crate) fn receive_data(&mut self, data: RelayData) -> Result<(), ExecServerError> {
        for ciphertext in self.inbound_ciphertexts.push(data.seq, data.payload)? {
            let plaintext = {
                let mut transport = self
                    .transport
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                transport
                    .as_mut()
                    .ok_or(ExecServerError::Closed)?
                    .decrypt(&ciphertext)
                    .map_err(|error| {
                        ExecServerError::Protocol(format!("Noise relay decryption failed: {error}"))
                    })?
            };
            let incoming_tx = &self.incoming_tx;
            self.inbound_decoder.push_with_limit(&plaintext, usize::MAX, |message| {
                incoming_tx.try_send(JsonRpcConnectionEvent::Message(message))
                    .map_err(|error| match error {
                        mpsc::error::TrySendError::Full(_) => ExecServerError::Protocol(
                            "Noise virtual stream inbound queue is full".to_string(),
                        ),
                        mpsc::error::TrySendError::Closed(_) => ExecServerError::Closed,
                    })
            })?;
        }
        Ok(())
    }
}

/// Start JSON-RPC processing for a completed handshake.
///
/// The returned value is the read half; the spawned task owns outbound framing
/// and reports its instance ID on exit so stream-ID reuse is safe.
pub(crate) fn spawn_noise_virtual_stream(
    stream_id: String,
    instance_id: u64,
    processor: ConnectionProcessor,
    physical_outgoing_tx: mpsc::Sender<Vec<u8>>,
    closed_stream_tx: mpsc::Sender<ClosedNoiseVirtualStream>,
    transport: NoiseTransport,
) -> NoiseVirtualStream {
    let (json_outgoing_tx, mut json_outgoing_rx) =
        mpsc::channel::<crate::connection::JsonRpcOutbound>(CHANNEL_CAPACITY);
    let (incoming_tx, incoming_rx) = mpsc::channel(CHANNEL_CAPACITY);
    let (disconnected_tx, disconnected_rx) = watch::channel(false);
    let transport = Arc::new(Mutex::new(Some(transport)));
    let writer_transport = Arc::clone(&transport);
    let processor_stream_id = stream_id.clone();
    let processor_closed_stream_tx = closed_stream_tx.clone();
    let writer_stream_id = stream_id;
    let writer_task = tokio::spawn(async move {
        let mut next_seq = 0u32;
        'writer: while let Some(message) = json_outgoing_rx.recv().await {
            // Each chunk becomes one Noise record and consumes one nonce.
            let framed = match frame_jsonrpc_message(&message.message) {
                Ok(framed) => framed,
                Err(error) => {
                    warn!("failed to frame Noise virtual stream JSON-RPC payload: {error}");
                    break;
                }
            };
            drop(message);
            for plaintext_record in framed.chunks(NOISE_RECORD_PLAINTEXT_LEN) {
                let Ok(permit) = physical_outgoing_tx.reserve().await else {
                    break 'writer;
                };
                let seq = match take_next_sequence(&mut next_seq) {
                    Ok(seq) => seq,
                    Err(error) => {
                        warn!("Noise virtual stream sequence exhausted: {error}");
                        break 'writer;
                    }
                };
                {
                    let mut guard = writer_transport
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    let Some(transport) = guard.as_mut() else {
                        break 'writer;
                    };
                    let ciphertext = match transport.encrypt(plaintext_record) {
                        Ok(ciphertext) => ciphertext,
                        Err(error) => {
                            warn!("failed to encrypt Noise virtual stream payload: {error}");
                            break 'writer;
                        }
                    };
                    let frame = RelayMessageFrame::data(writer_stream_id.clone(), seq, ciphertext);
                    permit.send(encode_relay_message_frame(&frame));
                }
            }
        }

        // The reset is best effort; the local close notification is not.
        let closed_stream = ClosedNoiseVirtualStream {
            stream_id: writer_stream_id.clone(),
            instance_id,
        };
        let reset =
            RelayMessageFrame::reset(writer_stream_id, NOISE_RELAY_RESET_REASON.to_string());
        {
            let guard = writer_transport
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if guard.is_some() {
                let _ = physical_outgoing_tx.try_send(encode_relay_message_frame(&reset));
            }
        }
        let _ = closed_stream_tx.send(closed_stream).await;
    });

    let writer_abort = writer_task.abort_handle();
    let connection = JsonRpcConnection {
        outgoing_tx: json_outgoing_tx,
        incoming_rx,
        disconnected_rx,
        task_handles: vec![writer_task],
        transport: JsonRpcTransport::Plain,
    };
    tokio::spawn(async move {
        processor
            .run_connection(connection, ConnectionTransport::Relay)
            .await;
        let _ = processor_closed_stream_tx
            .send(ClosedNoiseVirtualStream {
                stream_id: processor_stream_id,
                instance_id,
            })
            .await;
    });

    NoiseVirtualStream {
        incoming_tx,
        disconnected_tx,
        transport,
        inbound_ciphertexts: OrderedCiphertextFrames::default(),
        inbound_decoder: JsonRpcMessageDecoder::default(),
        writer_abort,
        instance_id,
    }
}

