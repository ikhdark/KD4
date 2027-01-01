//! A manual request belongs to the running model turn, not the submission queue.
//! Only that turn's worker may consume it, between settled generations or at final publication.
use std::sync::Arc;
use std::sync::Mutex;

use codex_analytics::CompactionPhase;
use codex_analytics::CompactionReason;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::WarningEvent;
use tokio_util::sync::CancellationToken;

use crate::client::ModelClientSession;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;

pub(crate) const COMPACTION_FAILED: &str = "Manual compaction failed; keeping the current context";

#[derive(Default)]
enum State {
    #[default]
    Idle,
    Requested,
    Running,
    Closed,
}

#[derive(Default)]
pub(crate) struct InlineCompaction(Mutex<State>);

impl InlineCompaction {
    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(crate) fn request(&self) -> bool {
        let mut state = self.state();
        match *state {
            State::Idle => *state = State::Requested,
            State::Requested | State::Running => {}
            State::Closed => return false,
        }
        true
    }

    /// A concurrent automatic checkpoint also satisfies the request. Retirement
    /// alone does not. Never hold the admission lock across provider I/O.
    pub(super) fn begin(&self) -> bool {
        let mut state = self.state();
        let requested = matches!(*state, State::Requested);
        if !matches!(*state, State::Closed) {
            *state = State::Running;
        }
        requested
    }

    pub(super) fn finish(&self) {
        let mut state = self.state();
        if matches!(*state, State::Running) {
            *state = State::Idle;
        }
    }

    /// Linearize the final drain with admission so a late request can neither
    /// disappear after the last sample nor follow the next user into a new turn.
    pub(crate) fn close(&self) -> bool {
        matches!(std::mem::replace(&mut *self.state(), State::Closed), State::Requested)
    }

    pub(crate) fn pending(&self) -> bool {
        matches!(*self.state(), State::Requested)
    }
}

pub(crate) async fn compact_at_boundary(
    sess: &Arc<Session>,
    ctx: &Arc<TurnContext>,
    client: &mut ModelClientSession,
    cancel: &CancellationToken,
) -> CodexResult<bool> {
    if cancel.is_cancelled() {
        return Err(CodexErr::TurnAborted);
    }
    let step = sess.capture_step_context(Arc::clone(ctx)).await?;
    let world = sess.build_world_state_for_step(&step).await;
    let result = super::remote::run_inline_remote_compact_task(
        sess,
        &step,
        client,
        &world,
        CompactionReason::UserRequested,
        CompactionPhase::MidTurn,
        super::remote::CheckpointSource::Provider,
        cancel,
    )
    .await;
    match result {
        Ok(_) => Ok(true),
        // Stop, hook vetoes and uncertain checkpoint commits are not retryable.
        Err(err @ (CodexErr::TurnAborted | CodexErr::Interrupted | CodexErr::Fatal(_))) => Err(err),
        Err(err) => {
            sess.send_event(
                ctx,
                EventMsg::Warning(WarningEvent {
                    message: format!("{COMPACTION_FAILED}: {err}"),
                }),
            )
            .await;
            Ok(false)
        }
    }
}
