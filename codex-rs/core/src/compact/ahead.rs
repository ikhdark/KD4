//! Recover a checkpoint that was installed before the end of the saved history.

mod order;

use std::sync::Arc;

use crate::context_manager::ContextManager;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use codex_protocol::error::CodexErr;
/// An installed early checkpoint that the provider has not answered to yet.
pub(super) struct Unconfirmed {
    /// The history it replaced, which the provider did accept.
    pub(super) before: ContextManager,
    pub(super) installed: ContextManager,
}

/// Remember what an early checkpoint replaced. Called together with the
/// replacement, under the session's state lock.
pub(crate) fn installed(sess: &Session, before: ContextManager, installed: ContextManager) {
    sess.services
        .session_extension_data
        .insert(Unconfirmed { before, installed });
}

/// The provider accepted this order or a later checkpoint superseded it.
pub(crate) fn clear_unconfirmed(sess: &Session) {
    sess.services
        .session_extension_data
        .remove::<Unconfirmed>();
}

pub(crate) fn reconstructed(sess: &Session, pending: Option<(ContextManager, ContextManager)>) {
    match pending {
        Some((before, checkpoint)) => installed(sess, before, checkpoint),
        None => clear_unconfirmed(sess),
    }
}

/// The early checkpoint in the live history, while it is unconfirmed.
pub(super) async fn unconfirmed(sess: &Session) -> Option<Arc<Unconfirmed>> {
    let unconfirmed = sess.services.session_extension_data.get::<Unconfirmed>()?;
    let live = sess.clone_history().await;
    (unconfirmed.installed.history_version() == live.history_version()).then_some(unconfirmed)
}

/// Whether the provider refused a request because of an early checkpoint. The
/// next compaction then replaces it, made from the history before it.
pub(crate) async fn refused(sess: &Session, turn_context: &TurnContext, error: &CodexErr) -> bool {
    let Some(reason) = order::refusal_reason(error) else {
        return false;
    };
    if unconfirmed(sess).await.is_none() {
        return false;
    }
    sess.record_diagnostic(
        "compaction_ahead_refused",
        serde_json::json!({"turn_id": turn_context.sub_id, "reason": reason}),
    )
    .await;
    true
}
