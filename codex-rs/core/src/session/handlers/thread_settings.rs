//! Owns answering a settings-only submission.

use codex_protocol::protocol::ThreadSettingsOverrides;

use crate::session::handlers::*;
use crate::session::session::SessionSettingsUpdate;

pub async fn update_thread_settings(
    sess: &Arc<Session>,
    sub_id: String,
    thread_settings: ThreadSettingsOverrides,
) -> Result<(), String> {
    let updates = SessionSettingsUpdate::from(thread_settings);
    match sess.update_settings_durable(&updates).await {
        Ok(msg) => {
            sess.select_reasoning_effort_for_unsampled_turn().await;
            let event = Event { id: sub_id, msg };
            sess.send_event_raw_with_persistence(event, /*persist*/ false)
                .await;
            Ok(())
        }
        Err(err) => {
            let codex_error_info = match &err {
                crate::session::ThreadSettingsUpdateError::Invalid(_) => CodexErrorInfo::BadRequest,
                crate::session::ThreadSettingsUpdateError::Persistence(_) => {
                    CodexErrorInfo::InternalServerError
                }
            };
            let message = err.to_string();
            // This error settles the settings request, not the current
            // turn. Rollout records do not retain the submission ID.
            sess.send_event_raw_with_persistence(
                Event {
                    id: sub_id,
                    msg: EventMsg::Error(ErrorEvent {
                        message: message.clone(),
                        replay_disposition: None,
                        codex_error_info: Some(codex_error_info),
                    }),
                },
                /*persist*/ false,
            )
            .await;
            Err(message)
        }
    }
}
