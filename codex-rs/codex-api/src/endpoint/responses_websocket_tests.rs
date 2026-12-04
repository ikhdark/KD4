use super::*;
use codex_protocol::error::WebsocketRecoveryReason;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;

fn staged(message: Message, write_id: usize) -> StagedWsMessage {
    StagedWsMessage {
        payload_bytes: message.len(),
        message,
        received_at: Instant::now(),
        write_id,
    }
}

#[test]
fn early_rejection_requires_current_write_and_an_unscoped_rejection() {
    let current = 2;
    let prior = 1;
    let reject = r#"{"type":"error","error":{"code":"previous_response_not_found"}}"#;
    for (text, write_id) in [
        (reject, prior),
        (
            r#"{"type":"error","error":{"code":"previous_response_not_found","response_id":"prev"}}"#,
            current,
        ),
        (
            r#"{"type":"response.created","response":{"id":"accepted"}}"#,
            current,
        ),
        (r#"{"type":"error","status":503}"#, current),
    ] {
        assert!(
            classify_early_rejection(staged(Message::Text(text.into()), write_id), prior).is_none()
        );
    }

    assert!(matches!(
        classify_early_rejection(staged(Message::Text(reject.into()), current), prior),
        Some(ApiError::WebsocketRejected {
            reason: WebsocketRecoveryReason::PreviousResponseNotFound,
            ..
        })
    ));
}

#[test]
fn early_close_or_oversize_text_cannot_guess_rejection() {
    let text = " ".repeat(WEBSOCKET_EARLY_ERROR_MAX_BYTES + 1);
    assert!(classify_early_rejection(staged(Message::Text(text.into()), 2), 1).is_none());

    for code in [CloseCode::Normal, CloseCode::Size] {
        let message = Message::Close(Some(CloseFrame {
            code,
            reason: "fixture".into(),
        }));
        assert!(classify_early_rejection(staged(message.clone(), 1), 1).is_none());
        let rejection = classify_early_rejection(staged(message, 2), 1);
        if code == CloseCode::Size {
            assert!(matches!(
                rejection,
                Some(ApiError::WebsocketRejected {
                    reason: WebsocketRecoveryReason::MessageTooLarge,
                    ..
                })
            ));
        } else {
            assert!(rejection.is_none());
        }
    }
}
