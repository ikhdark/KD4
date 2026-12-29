//! Tells clients which session files the thread index had to leave out.

use std::sync::Arc;

use codex_app_server_protocol_types::ConfigWarningNotification;
use codex_app_server_protocol_types::ServerNotification;
use codex_state::UnreadableRollout;
use tokio::sync::watch;
use tokio_util::task::AbortOnDropHandle;

use crate::outgoing_message::OutgoingMessageSender;

/// More would bury the message when a whole folder is damaged. The log names every file.
const MAX_LISTED_FILES: usize = 10;

pub(crate) fn unreadable_rollout_notice(
    rollouts: &[UnreadableRollout],
) -> Option<ServerNotification> {
    let (summary, path) = match rollouts {
        [] => return None,
        [rollout] => (
            "One session file cannot be read, so its conversation is missing from the history."
                .to_string(),
            Some(rollout.path.to_string_lossy().into_owned()),
        ),
        _ => (
            format!(
                "{} session files cannot be read, so their conversations are missing from the history.",
                rollouts.len()
            ),
            None,
        ),
    };
    let mut details = rollouts
        .iter()
        .take(MAX_LISTED_FILES)
        .map(|rollout| format!("{}: {}", rollout.path.display(), rollout.cause))
        .collect::<Vec<_>>();
    if let Some(unlisted) = rollouts.len().checked_sub(MAX_LISTED_FILES + 1) {
        details.push(format!("and {} more", unlisted + 1));
    }
    Some(ServerNotification::ConfigWarning(ConfigWarningNotification {
        summary,
        details: Some(details.join("\n")),
        path,
        range: None,
    }))
}

/// Tell every connected client about each file once, when it is found. A client that
/// connects later learns about the known files while it initializes.
pub(crate) fn spawn(
    mut unreadable: watch::Receiver<Vec<UnreadableRollout>>,
    outgoing: Arc<OutgoingMessageSender>,
) -> AbortOnDropHandle<()> {
    AbortOnDropHandle::new(tokio::spawn(async move {
        let mut told = Vec::new();
        loop {
            let known = unreadable.borrow_and_update().clone();
            let found = known
                .iter()
                .filter(|rollout| !told.contains(*rollout))
                .cloned()
                .collect::<Vec<_>>();
            if let Some(notice) = unreadable_rollout_notice(&found) {
                outgoing.send_server_notification(notice).await;
            }
            told = known;
            if unreadable.changed().await.is_err() {
                return;
            }
        }
    }))
}
