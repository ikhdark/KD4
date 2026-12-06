use super::*;
use codex_app_server_transport::OutgoingResponse;
use std::time::Duration;
use std::time::Instant;
use tokio::sync::oneshot;
use tokio::task::JoinSet;
use tokio::time::timeout;

const BURST_PAYLOAD_BYTES: usize = 9 * 1024 * 1024;

fn connection(
    remote: bool,
) -> (
    OutboundConnectionState,
    mpsc::Receiver<QueuedOutgoingMessage>,
    CancellationToken,
) {
    let (writer, receiver) = mpsc::channel(1);
    let disconnect = CancellationToken::new();
    let state = OutboundConnectionState::new(
        writer,
        Arc::new(AtomicBool::new(true)),
        Arc::new(AtomicBool::new(false)),
        Arc::new(OutboundNotificationOptOuts::new(HashSet::new())),
        Some(disconnect.clone()),
        CancellationToken::new(),
    );
    let state = if remote {
        state.with_remote_preview()
    } else {
        state
    };
    (state, receiver, disconnect)
}

fn response(id: i64, len: usize, retryable_history_page: bool) -> OutgoingMessage {
    OutgoingMessage::Response(OutgoingResponse {
        id: RequestId::Integer(id),
        result: serde_json::Value::String(char::from(b'a' + id as u8).to_string().repeat(len)),
        retryable_history_page,
    })
}

async fn receive(writer: &mut mpsc::Receiver<QueuedOutgoingMessage>) -> QueuedOutgoingMessage {
    timeout(Duration::from_secs(10), writer.recv())
        .await
        .expect("the independent delivery task must not stall")
        .expect("the route must remain open")
}

fn assert_response(message: &QueuedOutgoingMessage, id: i64, len: usize) {
    let OutgoingMessage::Response(response) = &message.message else {
        panic!("the router must not replace an admitted response");
    };
    assert_eq!(response.id, RequestId::Integer(id));
    let payload = response.result.as_str().expect("exact response result");
    assert_eq!(payload.len(), len);
    assert!(payload.bytes().all(|byte| byte == b'a' + id as u8));
}

#[tokio::test]
async fn remote_response_burst_preserves_fifo_credit_and_other_routes() {
    let remote_id = ConnectionId(8);
    let other_id = ConnectionId(9);
    let (remote, mut remote_writer, remote_disconnect) = connection(true);
    let (other, mut other_writer, _) = connection(false);
    let mut connections = HashMap::from([(remote_id, remote), (other_id, other)]);
    let mut deliveries = JoinSet::new();
    let (receipt_tx, receipt_rx) = oneshot::channel();

    assert!(
        !send_message_to_connection(
            &mut connections,
            remote_id,
            response(1, BURST_PAYLOAD_BYTES, false),
            None,
            false,
            &mut deliveries,
        )
        .await
    );
    assert!(
        !send_message_to_connection(
            &mut connections,
            remote_id,
            response(2, BURST_PAYLOAD_BYTES, false),
            Some(OutgoingWriteReceipt {
                writer: receipt_tx,
                filtered: None,
            }),
            false,
            &mut deliveries,
        )
        .await
    );
    assert!(
        !send_message_to_connection(
            &mut connections,
            other_id,
            response(3, 4, false),
            None,
            false,
            &mut deliveries,
        )
        .await
    );

    // This writer can make progress even though the Remote writer has only
    // one slot and its first response still owns the ordinary byte credit.
    assert_response(&receive(&mut other_writer).await, 3, 4);
    let first = receive(&mut remote_writer).await;
    let mut second = receive(&mut remote_writer).await;
    assert_response(&first, 1, BURST_PAYLOAD_BYTES);
    assert_response(&second, 2, BURST_PAYLOAD_BYTES);
    let reserve = Arc::clone(
        &connections[&remote_id]
            .stdio_delivery
            .as_ref()
            .expect("live delivery owner")
            .single_frame_reserve,
    );
    assert_eq!(reserve.available_permits(), 0);
    assert!(
        second
            .encoded_json
            .as_ref()
            .is_some_and(|encoding| encoding.streamed_len.is_some())
    );

    // Only the writer owns and can settle the original receipt.
    let written_at = Instant::now();
    second
        .write_complete_tx
        .take()
        .unwrap()
        .send(written_at)
        .unwrap();
    assert_eq!(receipt_rx.await.unwrap(), written_at);
    drop(second);
    assert_eq!(reserve.available_permits(), 1);
    drop(first);
    assert!(!remote_disconnect.is_cancelled());
}

#[tokio::test]
async fn oversized_frame_and_remote_burst_share_one_allowance() {
    let remote_id = ConnectionId(8);
    let native_id = ConnectionId(9);
    let (remote, mut remote_writer, remote_disconnect) = connection(true);
    let (native, mut native_writer, native_disconnect) = connection(false);
    let native = native.with_stdio_delivery(native_id);
    let mut connections = HashMap::from([(remote_id, remote), (native_id, native)]);
    let mut deliveries = JoinSet::new();

    for (id, len) in [(1, STDIO_DELIVERY_BYTES), (2, BURST_PAYLOAD_BYTES)] {
        assert!(
            !send_message_to_connection(
                &mut connections,
                remote_id,
                response(id, len, false),
                None,
                false,
                &mut deliveries,
            )
            .await
        );
    }
    let oversized = receive(&mut remote_writer).await;
    let ordinary = receive(&mut remote_writer).await;
    assert_response(&oversized, 1, STDIO_DELIVERY_BYTES);
    assert_response(&ordinary, 2, BURST_PAYLOAD_BYTES);
    assert!(
        send_message_to_connection(
            &mut connections,
            remote_id,
            response(3, BURST_PAYLOAD_BYTES, false),
            None,
            false,
            &mut deliveries,
        )
        .await,
        "allow no second out-of-budget frame while the consumer still holds both leases"
    );

    assert!(!connections.contains_key(&remote_id));
    assert!(remote_disconnect.is_cancelled());
    assert!(!native_disconnect.is_cancelled());
    assert_eq!(
        connections[&native_id]
            .stdio_drain()
            .unwrap()
            .completed_connection(),
        Some(native_id)
    );
    assert!(
        !send_message_to_connection(
            &mut connections,
            native_id,
            response(4, 4, false),
            None,
            false,
            &mut deliveries,
        )
        .await
    );
    assert_response(&receive(&mut native_writer).await, 4, 4);
}

#[tokio::test]
async fn remote_response_can_use_the_reserve_when_only_node_credit_is_short() {
    let remote_id = ConnectionId(8);
    let (remote, mut writer, _) = connection(true);
    let mut connections = HashMap::from([(remote_id, remote)]);
    let mut deliveries = JoinSet::new();
    let small_response = response(2, 4, false);
    let remaining = codex_app_server_transport::serialized_request_bytes_up_to(
        &small_response,
        STDIO_STAGED_MESSAGE_BYTES,
    );
    assert!(remaining < STDIO_STAGED_MESSAGE_BYTES);
    let envelope_bytes = codex_app_server_transport::serialized_request_bytes_up_to(
        &response(1, 0, false),
        STDIO_STAGED_MESSAGE_BYTES,
    );
    let payload_bytes = STDIO_DELIVERY_BYTES - envelope_bytes - remaining;
    for message in [response(1, payload_bytes, false), small_response] {
        assert!(
            !send_message_to_connection(
                &mut connections,
                remote_id,
                message,
                None,
                false,
                &mut deliveries,
            )
            .await
        );
    }
    let first = receive(&mut writer).await;
    let second = receive(&mut writer).await;
    assert_response(&first, 1, payload_bytes);
    assert_response(&second, 2, 4);
}

#[tokio::test]
async fn native_retryable_history_page_still_gets_same_id_overload_in_fifo() {
    let native_id = ConnectionId(7);
    let (native, mut writer, disconnect) = connection(false);
    let mut connections = HashMap::from([(native_id, native.with_stdio_delivery(native_id))]);
    let mut deliveries = JoinSet::new();
    for id in [1, 2] {
        assert!(
            !send_message_to_connection(
                &mut connections,
                native_id,
                response(id, STDIO_DELIVERY_BYTES, true),
                None,
                false,
                &mut deliveries,
            )
            .await
        );
    }
    let oversized = receive(&mut writer).await;
    let retry = receive(&mut writer).await;
    assert_response(&oversized, 1, STDIO_DELIVERY_BYTES);
    let OutgoingMessage::Error(error) = retry.message else {
        panic!("concurrent native history page should get an overload error");
    };
    assert_eq!(error.id, RequestId::Integer(2));
    assert!(!disconnect.is_cancelled());
}

#[test]
fn only_native_stdio_admission_failure_notifies_stdio_retirement() {
    let native_id = ConnectionId(7);
    let (native, _, _) = connection(false);
    let native = native.with_stdio_delivery(native_id);
    let (remote, _, _) = connection(true);
    let (other, _, _) = connection(false);
    assert_eq!(native.failed_native_stdio_generation(), Some(native_id));
    assert_eq!(remote.failed_native_stdio_generation(), None);
    assert_eq!(other.failed_native_stdio_generation(), None);
    assert!(
        native
            .stdio_drain()
            .unwrap()
            .completed_connection()
            .is_none()
    );
}
