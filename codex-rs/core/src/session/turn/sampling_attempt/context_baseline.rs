//! Owns committing the context baseline of the attempt the provider accepted.

use codex_protocol::error::CodexErr;
use codex_protocol::error::Result as CodexResult;

use crate::client::ModelClientSession;
use crate::client_common::ResponseAttemptIdentity;
use crate::session::session::Session;
use crate::session::turn::sampling_admission::BoundContextAttempts;

/// Runs on every response event; the first one settles `context_baseline_committed`.
pub(super) async fn commit_accepted_context_baseline(
    context_baseline_committed: &mut bool,
    attempt_identity: Option<&ResponseAttemptIdentity>,
    bound_context_attempts: &BoundContextAttempts,
    sess: &Session,
    client_session: &mut ModelClientSession,
) -> CodexResult<()> {
    if !*context_baseline_committed && let Some(identity) = attempt_identity {
        let context_baseline_was_bound = bound_context_attempts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .any(|(sampling_request_id, physical_attempt_id)| {
                sampling_request_id == &identity.sampling_request_id
                    && physical_attempt_id == &identity.physical_attempt_id
            });
        if !context_baseline_was_bound {
            // Unchanged world state does not stage a context candidate. Avoid taking the
            // session-state lock on the first response event when there is nothing to commit.
            *context_baseline_committed = true;
        } else {
            match sess
                .commit_context_baseline_candidate(
                    &identity.sampling_request_id,
                    &identity.physical_attempt_id,
                )
                .await
            {
                Ok(true) => *context_baseline_committed = true,
                Ok(false) => {
                    sess.mark_context_baseline_unknown().await;
                    client_session.invalidate_provider_history_inheritance(
                        "prepared context did not match the provider-accepted attempt",
                    );
                    return Err(CodexErr::Fatal(
                        "provider accepted a sampling attempt without a matching prepared context"
                            .to_string(),
                    ));
                }
                Err(err) => {
                    sess.mark_context_baseline_unknown().await;
                    client_session.invalidate_provider_history_inheritance(
                        "authoritative context persistence failed after provider acceptance",
                    );
                    return Err(CodexErr::Fatal(format!(
                        "provider accepted sampling attempt but authoritative context persistence failed: {err}"
                    )));
                }
            }
        }
    }
    Ok(())
}
