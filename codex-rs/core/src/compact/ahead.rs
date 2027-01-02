//! Prepare a compaction checkpoint beside the turn, before the window is full.
//!
//! The provider writes a checkpoint for about a minute, and a turn that waits
//! for it stands still. When little room is left and a summary will cost
//! less than retiring old tool results, the request starts early, from a settled snapshot
//! and on its own connection, while the turn goes on. The checkpoint replaces
//! exactly that snapshot; everything recorded since follows it unchanged.
//!
//! An early attempt can only help. It has one try per window and reports
//! nothing: if it fails or takes too long, or the history, settings or account
//! it was made for are gone, the window compacts inside the turn as it always
//! did. Until the checkpoint is committed, nothing of it reaches the saved
//! history.
//!
//! A compaction inside the turn ends with its checkpoint. After an early one,
//! older items follow it. Until the provider has answered to that order once,
//! the replaced history is kept. If the provider refuses, the turn compacts that
//! history in the usual order and goes on, and this process stops starting early.

mod order;

use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;

use super::analytics::CompactionAnalyticsDetails;
use super::remote::RemoteCompactV2Attempt;
use super::remote::RequestLane;
use super::remote::run_remote_compact_v2_attempt;
use crate::client::ModelClientSession;
use crate::codex_thread::ThreadConfigSnapshot;
use crate::context_manager::ContextManager;
use crate::responses_metadata::CompactionTurnMetadata;
use crate::session::history_replacement::ReplacementBasis;
use crate::session::session::Session;
use crate::session::step_context::StepContext;
use crate::session::turn_context::TurnContext;
use crate::tools::ToolRouter;
use codex_analytics::CompactionPhase;
use codex_analytics::CompactionReason;
use codex_analytics::CompactionTrigger;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::HookEventName;
use tokio::sync::oneshot;
use tokio::sync::oneshot::error::TryRecvError;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tokio_util::sync::DropGuard;

/// Start with this much of the window left. At 15,000 tokens, 19 of 33 recorded
/// checkpoints were not ready at the limit and their turns stood still for 650
/// seconds in total. Four in five of those checkpoints took 58 to 276 seconds. At
/// this value the same turns wait for about 180, and a window ends about six
/// requests earlier.
pub(crate) const START_HEADROOM_TOKENS: i64 = 25_000;

/// Longest a turn at its limit counts on an attempt, measured from its start.
/// The slowest known checkpoint took five minutes. The request itself gives up
/// only after fifteen, because its whole generation is silent.
const LONGEST_ATTEMPT: Duration = Duration::from_secs(6 * 60);

/// The provider refused the order that an early checkpoint leaves. The answer
/// holds for every thread of this process.
static ORDER_REFUSED: AtomicBool = AtomicBool::new(false);

/// The early checkpoint of the running turn. Dropping it stops the request.
#[derive(Default)]
pub(crate) struct AheadCompaction(Option<Box<RunningAttempt>>);

/// A finished checkpoint that applied to the history when it was taken.
pub(crate) struct ReadyCheckpoint(pub(super) Box<RemoteCompactV2Attempt>);

struct RunningAttempt {
    checkpoint: oneshot::Receiver<Box<RemoteCompactV2Attempt>>,
    started: Instant,
    /// Must still hold when the checkpoint goes in, like the history.
    settings: ThreadConfigSnapshot,
    source: ContextManager,
    _stop_on_drop: DropGuard,
}

/// How an attempt ended that produced no installed checkpoint.
#[derive(Clone, Copy, Debug)]
pub(super) enum Unused {
    NoCheckpoint,
    TookTooLong,
    AccountChanged,
    SettingsChanged,
    HistoryChanged,
    NotInstalled,
}

impl Unused {
    fn as_str(self) -> &'static str {
        match self {
            Self::NoCheckpoint => "no_checkpoint",
            Self::TookTooLong => "took_too_long",
            Self::AccountChanged => "account_changed",
            Self::SettingsChanged => "settings_changed",
            Self::HistoryChanged => "history_changed",
            Self::NotInstalled => "not_installed",
        }
    }

    pub(super) async fn record(
        self,
        sess: &Session,
        turn_context: &TurnContext,
        detail: Option<String>,
    ) {
        sess.record_diagnostic(
            "compaction_ahead_unused",
            serde_json::json!({
                "turn_id": turn_context.sub_id,
                "reason": self.as_str(),
                "detail": detail,
            }),
        )
        .await;
    }
}

impl AheadCompaction {
    /// Whether this window can still get an early attempt.
    pub(crate) fn can_start(&self, sess: &Session) -> bool {
        if self.is_running() {
            return false;
        }
        if ORDER_REFUSED.load(Ordering::Relaxed) {
            return false;
        }
        // A compaction hook decides before the provider is asked, and with the
        // turn standing still. Its compactions stay inside the turn.
        let hooks = sess.hooks();
        !hooks.has_handler_for(HookEventName::PreCompact)
            && !hooks.has_handler_for(HookEventName::PostCompact)
    }

    /// Start the request for this window. Call at a settled boundary, where
    /// every recorded tool call has its result.
    pub(crate) async fn start(
        &mut self,
        sess: &Arc<Session>,
        step_context: &Arc<StepContext>,
        client_session: &ModelClientSession,
        tool_router: &Arc<ToolRouter>,
    ) {
        if !self.can_start(sess) {
            return;
        }
        let settings = sess.thread_config_snapshot().await;
        let Some(snapshot) = sess.claim_ahead_snapshot().await else {
            return;
        };
        let source = snapshot.clone();
        let timing = step_context.turn.open_request_beside_turn();
        let (sent, checkpoint) = oneshot::channel();
        let mut stop_on_drop = None;
        sess.spawn_active_turn_auxiliary(|active, cancellation_token| {
            stop_on_drop = Some(cancellation_token.clone().drop_guard());
            let sess = Arc::clone(sess);
            let step_context = Arc::clone(step_context);
            let mut client_session = client_session.new_session_beside();
            let tool_router = Arc::clone(tool_router);
            async move {
                if active.sub_id != step_context.turn.sub_id {
                    return;
                }
                let attempt = Box::pin(run_remote_compact_v2_attempt(
                    &sess,
                    &step_context,
                    Some(&mut client_session),
                    CompactionTurnMetadata::new(
                        CompactionTrigger::Auto,
                        CompactionReason::ContextLimit,
                        CompactionPhase::MidTurn,
                    ),
                    &mut CompactionAnalyticsDetails::default(),
                    snapshot,
                    RequestLane::Beside {
                        tool_router: &tool_router,
                        timing: &timing,
                    },
                    &cancellation_token,
                ))
                .await;
                // A stopped request can still get its receipt. The turn's
                // finalizer settles it after this task has ended.
                if !cancellation_token.is_cancelled() {
                    sess.settle_request_beside_turn(&step_context.turn, &timing)
                        .await;
                }
                match attempt {
                    Ok(attempt) => {
                        let _ = sent.send(Box::new(attempt));
                    }
                    Err(error) => tracing::info!(target: "codex_core::compact",
                        turn_id = %step_context.turn.sub_id, %error,
                        "the checkpoint beside the turn failed; the window compacts in the turn"),
                }
            }
        })
        .await;
        self.0 = stop_on_drop.map(|guard| Box::new(RunningAttempt {
            checkpoint,
            started: Instant::now(),
            source,
            settings,
            _stop_on_drop: guard,
        }));
    }

    pub(crate) fn is_running(&self) -> bool {
        self.0.is_some()
    }

    /// Stop the request without reopening the window's early attempt.
    pub(crate) fn abandon(&mut self) {
        self.0 = None;
    }

    /// The finished checkpoint, if there is one that still applies.
    pub(crate) async fn take_ready(
        &mut self,
        sess: &Session,
        turn_context: &TurnContext,
    ) -> Option<ReadyCheckpoint> {
        let Some(running) = &mut self.0 else {
            return None;
        };
        let arrived = match running.checkpoint.try_recv() {
            Err(TryRecvError::Empty) => {
                // Don't wait at the limit for a snapshot we already know
                // cannot be installed. Dropping the attempt cancels it.
                let live = sess.clone_history().await;
                if ReplacementBasis::SettledPrefix.newer_items(&running.source, &live).is_some() {
                    return None;
                }
                Err(Unused::HistoryChanged)
            }
            arrived => arrived.map_err(|_| Unused::NoCheckpoint),
        };
        self.take_arrived(sess, turn_context, arrived).await
    }

    /// Wait for what is left of the attempt, then take it like `take_ready`.
    pub(super) async fn finish(
        &mut self,
        sess: &Session,
        turn_context: &TurnContext,
        cancellation_token: &CancellationToken,
    ) -> CodexResult<Option<ReadyCheckpoint>> {
        let Some(running) = &mut self.0 else {
            return Ok(None);
        };
        let deadline = running.started + LONGEST_ATTEMPT;
        let arrived = tokio::select! {
            _ = cancellation_token.cancelled() => return Err(CodexErr::TurnAborted),
            arrived = tokio::time::timeout_at(deadline, &mut running.checkpoint) => match arrived {
                Ok(arrived) => arrived.map_err(|_| Unused::NoCheckpoint),
                Err(_) => Err(Unused::TookTooLong),
            },
        };
        Ok(self.take_arrived(sess, turn_context, arrived).await)
    }

    /// The attempt has ended and is spent. Its checkpoint counts only if the
    /// account, settings and history it was made for are still there.
    async fn take_arrived(
        &mut self,
        sess: &Session,
        turn_context: &TurnContext,
        arrived: Result<Box<RemoteCompactV2Attempt>, Unused>,
    ) -> Option<ReadyCheckpoint> {
        let Some(attempt) = self.0.take() else {
            unreachable!("only a running attempt can arrive");
        };
        let RunningAttempt { settings, .. } = *attempt;
        let unused = match arrived {
            Err(unused) => unused,
            Ok(attempt) if sess.latest_dispatched_account().await != attempt.account => {
                Unused::AccountChanged
            }
            Ok(_) if sess.thread_config_snapshot().await != settings => Unused::SettingsChanged,
            Ok(attempt) => {
                // The commit checks the history again under its own gate. Asking here
                // keeps a checkpoint that cannot go in from being shown as a compaction.
                let live = sess.clone_history().await;
                if ReplacementBasis::SettledPrefix
                    .newer_items(&attempt.source_history, &live)
                    .is_some()
                {
                    return Some(ReadyCheckpoint(attempt));
                }
                Unused::HistoryChanged
            }
        };
        unused.record(sess, turn_context, None).await;
        None
    }
}

/// An installed early checkpoint that the provider has not answered to yet.
pub(super) struct Unconfirmed {
    /// The history it replaced, which the provider did accept.
    pub(super) before: ContextManager,
    pub(super) installed: ContextManager,
}

/// The provider refused an early checkpoint, and its replacement has no answer
/// yet. Only that answer shows that the order was the reason.
struct Refused;

/// Remember what an early checkpoint replaced. Called together with the
/// replacement, under the session's state lock.
pub(crate) fn installed(sess: &Session, before: ContextManager, installed: ContextManager) {
    sess.services
        .session_extension_data
        .insert(Unconfirmed { before, installed });
}

/// A compaction in the usual order went in, which leaves nothing to confirm.
pub(crate) fn replaced(sess: &Session) {
    sess.services
        .session_extension_data
        .remove::<Unconfirmed>();
}

/// Replay changes the prompt even on rollback. A refusal in the displaced
/// history must not turn a later answer into a process-wide order verdict.
pub(crate) fn reconstructed(sess: &Session, pending: Option<(ContextManager, ContextManager)>) {
    sess.services.session_extension_data.remove::<Refused>();
    match pending {
        Some((before, checkpoint)) => installed(sess, before, checkpoint),
        None => replaced(sess),
    }
}

/// The provider answered to the live history.
pub(crate) fn confirm(sess: &Session) {
    let marks = &sess.services.session_extension_data;
    // If recovery stopped before the replacement committed, this answer
    // accepted the early order itself, not its replacement.
    let early = marks.remove::<Unconfirmed>();
    if marks.remove::<Refused>().is_some() && early.is_none() {
        ORDER_REFUSED.store(true, Ordering::Relaxed);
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
    // Another failure is not confirmation of a previous recovery.
    let marks = &sess.services.session_extension_data;
    marks.remove::<Refused>();
    let Some(reason) = order::refusal_reason(error) else {
        return false;
    };
    if unconfirmed(sess).await.is_none() {
        return false;
    }
    marks.insert(Refused);
    sess.record_diagnostic(
        "compaction_ahead_refused",
        serde_json::json!({"turn_id": turn_context.sub_id, "reason": reason}),
    )
    .await;
    true
}

/// An error before the commit only drops a prepared checkpoint. Cancellation
/// still ends the turn.
pub(crate) fn dropped(error: CodexErr) -> CodexErr {
    match error {
        CodexErr::TurnAborted | CodexErr::Interrupted => error,
        error => CodexErr::InvalidRequest(error.to_string()),
    }
}

/// The new window must end up at two thirds of what it may hold or less, the
/// steady state that retirement aims for as well. Otherwise too much was
/// recorded since the snapshot, and only a checkpoint of all of it helps.
pub(super) async fn require_relief(
    sess: &Session,
    turn_context: &TurnContext,
    source: &ContextManager,
    replacement: &[ResponseItem],
) -> CodexResult<()> {
    let limits = [
        turn_context.model_context_window(),
        turn_context.model_info.auto_compact_token_limit(),
    ];
    let Some(window) = limits.into_iter().flatten().min() else {
        return Ok(());
    };
    let live = sess.clone_history().await;
    let newer = ReplacementBasis::SettledPrefix
        .newer_items(source, &live)
        .ok_or_else(|| CodexErr::InvalidRequest("the history changed".to_string()))?;
    let mut candidate = live.clone();
    candidate.replace(
        replacement
            .iter()
            .chain(newer)
            .cloned()
            .collect(),
    );
    let tokens = candidate
        .estimate_token_count(
            &turn_context.model_info.input_modalities,
            &turn_context.base_instructions,
        )
        .ok_or_else(|| CodexErr::InvalidRequest("its size is unknown".to_string()))?;
    if tokens.saturating_mul(3) > window.saturating_mul(2) {
        return Err(CodexErr::InvalidRequest(format!(
            "{tokens} tokens would remain in a window of {window}"
        )));
    }
    Ok(())
}
