//! Owns telling the user, once per turn, that restored images were not sent.

use std::sync::Arc;

use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::WarningEvent;

use crate::session::session::Session;
use crate::session::turn_context::TurnContext;

pub(super) async fn warn_restored_images_omitted(sess: &Arc<Session>, turn_context: &Arc<TurnContext>) {
    #[derive(Default)]
    struct RestoredImageNoticeSent(std::sync::atomic::AtomicBool);

    let notice = turn_context.extension_data.get_or_init(RestoredImageNoticeSent::default);
    if !notice.0.swap(true, std::sync::atomic::Ordering::Relaxed) {
        sess.send_event(turn_context, EventMsg::Warning(WarningEvent {
            message: "Restored images were omitted from this request because the selected model only accepts text. The images remain in the conversation. Switch to an image-capable model to use them.".to_string(),
        })).await;
    }
}
