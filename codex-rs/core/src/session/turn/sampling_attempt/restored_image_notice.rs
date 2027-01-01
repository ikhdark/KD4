//! Owns telling the user, once per turn, that images of earlier messages were not sent.

use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::WarningEvent;

use crate::session::session::Session;
use crate::session::turn_context::TurnContext;

pub(in crate::session::turn) async fn warn_earlier_images_omitted(sess: &Session, turn_context: &TurnContext) {
    #[derive(Default)]
    struct RestoredImageNoticeSent(std::sync::atomic::AtomicBool);

    let notice = turn_context.extension_data.get_or_init(RestoredImageNoticeSent::default);
    if !notice.0.swap(true, std::sync::atomic::Ordering::Relaxed) {
        sess.send_event(turn_context, EventMsg::Warning(WarningEvent {
            message: "Images of earlier messages were omitted from this request because the selected model only accepts text. The images remain in the conversation. Switch to an image-capable model to use them.".to_string(),
        })).await;
    }
}
