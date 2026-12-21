use super::*;
use codex_otel::current_span_w3c_trace_context;

/// Receiver-owned admission metadata stays out of the public submission protocol.
#[derive(Debug)]
pub(crate) struct MailboxAdmission {
    pub(super) ack: oneshot::Sender<CodexResult<()>>,
    pub(super) validation_origin: Option<(String, String)>,
    pub(super) task_message: Option<crate::agent::control::MailboxTaskMessage>,
}

/// Queued until dispatch commits to replacement under the task-start gate.
#[derive(Debug, Default)]
pub(crate) struct ManualCompactAdmission(std::sync::atomic::AtomicU8);

impl ManualCompactAdmission {
    const PENDING: u8 = 0;
    const CANCELLED: u8 = 1;
    const DISPATCH_CLAIMED: u8 = 2;

    fn cancel(&self) -> bool {
        let state = self.0.compare_exchange(
            Self::PENDING, Self::CANCELLED, std::sync::atomic::Ordering::AcqRel,
            std::sync::atomic::Ordering::Acquire,
        );
        !matches!(state, Err(Self::DISPATCH_CLAIMED))
    }

    pub(crate) fn is_cancelled(&self) -> bool {
        self.0.load(std::sync::atomic::Ordering::Acquire) == Self::CANCELLED
    }

    pub(crate) fn install(&self) -> bool {
        self.0.compare_exchange(
            Self::PENDING, Self::DISPATCH_CLAIMED, std::sync::atomic::Ordering::AcqRel,
            std::sync::atomic::Ordering::Acquire,
        ).is_ok()
    }
}

#[derive(Debug)]
pub(crate) struct QueuedSubmission {
    pub(crate) submission: Submission,
    pub(crate) mailbox_admission: Option<MailboxAdmission>,
    pub(crate) terminal_cleanup: Option<oneshot::Sender<Result<(), String>>>,
    pub(crate) manual_compact: Option<Arc<ManualCompactAdmission>>,
    // Held through forwarding, deferred preparation, and dispatch. Dropping any
    // cancelled or rejected submission releases its admission automatically.
    pub(crate) preparation_permit: Option<tokio::sync::OwnedSemaphorePermit>,
}

pub(super) fn is_submission_control(op: &Op) -> bool {
    matches!(
        op,
        Op::Interrupt
            | Op::Shutdown
            | Op::ExecApproval { .. }
            | Op::PatchApproval { .. }
            | Op::UserInputAnswer { .. }
            | Op::RequestPermissionsResponse { .. }
            | Op::DynamicToolResponse { .. }
            | Op::ResolveElicitation { .. }
    )
}

impl Codex {
    /// Submit the `op` wrapped in a `Submission` with a unique ID.
    pub async fn submit(&self, op: Op) -> CodexResult<String> {
        self.submit_with_trace(op, /*trace*/ None).await
    }

    pub async fn submit_with_trace(
        &self,
        op: Op,
        trace: Option<W3cTraceContext>,
    ) -> CodexResult<String> {
        let id = new_submission_id();
        let sub = Submission {
            id: id.clone(),
            op,
            client_user_message_id: None,
            trace,
        };
        self.submit_with_id(sub).await?;
        Ok(id)
    }

    pub fn reserve_turn_id(&self) -> String {
        new_submission_id()
    }

    /// Use sparingly: prefer `submit()` so Codex is responsible for generating
    /// unique IDs for each submission.
    pub async fn submit_with_id(&self, sub: Submission) -> CodexResult<()> {
        Self::await_mailbox_admission(
            self.enqueue_submission(sub, /*validation_origin*/ None, /*task_message*/ None)
                .await?,
        )
        .await
    }

    /// A one-shot caller must observe rejection before waiting for a terminal
    /// that will never exist for an unaccepted turn.
    pub(crate) async fn submit_with_start_admission(
        &self,
        sub: Submission,
        execution_guard: Option<crate::agent::control::AgentExecutionGuard>,
        cancellation: CancellationToken,
    ) -> CodexResult<()> {
        if cancellation.is_cancelled() {
            return Err(CodexErr::TurnAborted);
        }
        let turn_id = sub.id.clone();
        let (tx, mut rx) = tokio::sync::oneshot::channel();
        {
            let mut state = self.session.task_start_state.lock().await;
            match state.pending_start_only_admissions.entry(turn_id.clone()) {
                std::collections::hash_map::Entry::Vacant(entry) => {
                    entry.insert((tx, cancellation.clone()));
                }
                std::collections::hash_map::Entry::Occupied(_) => {
                    return Err(CodexErr::InvalidRequest(format!(
                        "turn id {turn_id} already has a pending start admission"
                    )));
                }
            }
        }
        // The start has no mailbox acknowledgement. Cancellation can win
        // only before the queue owns the input; afterwards the task-start
        // gate observes the same token and resolves the acknowledgement.
        debug_assert!(matches!(&sub.op, Op::UserInput { .. }));
        let submitted = tokio::select! {
            biased;
            _ = cancellation.cancelled() => Err(CodexErr::TurnAborted),
            result = self.submit_with_execution_guard(
                sub,
                execution_guard,
                /*validation_origin*/ None,
                /*task_message*/ None,
            ) => result,
        };
        if let Err(error) = submitted {
            self.remove_pending_start(&turn_id).await;
            return Err(error);
        }
        // A loop resolves every admission it receives before it terminates. Input
        // lost on the way (a delegate proxy drops it once the child loop is gone)
        // or a loop that ended abnormally would leave this sender parked in the
        // session, so stop waiting once intake is closed and the loop has ended.
        let loop_gone = async {
            self.tx_sub.closed().await;
            let _ = self.session_loop_termination.clone().await;
        };
        let admitted = tokio::select! {
            biased;
            admitted = &mut rx => admitted,
            () = loop_gone => {
                if self.remove_pending_start(&turn_id).await {
                    return Err(CodexErr::InternalAgentDied);
                }
                rx.await
            }
        };
        admitted.unwrap_or_else(|_| {
            Err(CodexErr::Fatal(format!(
                "turn start admission acknowledgement was dropped for {turn_id}"
            )))
        })
    }

    async fn remove_pending_start(&self, turn_id: &str) -> bool {
        self.session
            .task_start_state
            .lock()
            .await
            .pending_start_only_admissions
            .remove(turn_id)
            .is_some()
    }

    pub(crate) async fn submit_with_execution_guard(
        &self,
        sub: Submission,
        execution_guard: Option<crate::agent::control::AgentExecutionGuard>,
        validation_origin: Option<(String, String)>,
        task_message: Option<crate::agent::control::MailboxTaskMessage>,
    ) -> CodexResult<()> {
        let registration = self
            .session
            .services
            .agent_control
            .register_execution_permit(self.session.thread_id, &sub.id, execution_guard)?;
        let admission = self.enqueue_submission(sub, validation_origin, task_message).await?;
        // Commit synchronously at handoff, before cancellation of the sender
        // can interrupt a wait for the receiver's mailbox acknowledgement.
        registration.commit();
        Self::await_mailbox_admission(admission).await
    }

    async fn enqueue_submission(
        &self,
        sub: Submission,
        validation_origin: Option<(String, String)>,
        task_message: Option<crate::agent::control::MailboxTaskMessage>,
    ) -> CodexResult<Option<oneshot::Receiver<CodexResult<()>>>> {
        self.enqueue_submission_with_completion(
            sub,
            validation_origin,
            task_message,
            /*terminal_cleanup*/ None,
        )
        .await
    }

    pub(crate) async fn clean_background_terminals(
        &self,
        trace: Option<W3cTraceContext>,
    ) -> Result<(), String> {
        let (tx, rx) = oneshot::channel();
        self.enqueue_submission_with_completion(
            Submission {
                id: new_submission_id(),
                op: Op::CleanBackgroundTerminals,
                client_user_message_id: None,
                trace,
            },
            /*validation_origin*/ None,
            /*task_message*/ None,
            Some(tx),
        )
        .await
        .map_err(|error| error.to_string())?;
        rx.await.map_err(|_| "thread closed before background terminal cleanup was confirmed".to_string())?
    }

    async fn enqueue_submission_with_completion(
        &self,
        mut sub: Submission,
        validation_origin: Option<(String, String)>,
        task_message: Option<crate::agent::control::MailboxTaskMessage>,
        terminal_cleanup: Option<oneshot::Sender<Result<(), String>>>,
    ) -> CodexResult<Option<oneshot::Receiver<CodexResult<()>>>> {
        if self.rx_event.is_closed() {
            // Required stream failure is fatal to this runtime. Closing intake
            // runs the existing submission-loop teardown, retaining its owners.
            self.tx_sub.close();
            return Err(CodexErr::InternalAgentDied);
        }
        let preparation_permit = if is_submission_control(&sub.op) {
            None
        } else {
            Some(tokio::select! {
                biased;
                _ = self.tx_sub.closed() => return Err(CodexErr::InternalAgentDied),
                permit = Arc::clone(&self.session.submission_preparation_slots).acquire_owned() => {
                    permit.map_err(|_| CodexErr::InternalAgentDied)?
                }
            })
        };
        if sub.trace.is_none() {
            sub.trace = current_span_w3c_trace_context();
        }
        let (mailbox_admission, admission_rx) =
            if matches!(&sub.op, Op::InterAgentCommunication { .. }) {
                let (tx, rx) = oneshot::channel();
                (
                    Some(MailboxAdmission {
                        ack: tx,
                        validation_origin,
                        task_message,
                    }),
                    Some(rx),
                )
            } else {
                (None, None)
            };
        let manual_compact = if matches!(&sub.op, Op::Compact) {
            let mut pending = self.session.manual_compactions.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            pending.retain(|_, admission| admission.strong_count() != 0);
            if pending.contains_key(&sub.id) {
                return Err(CodexErr::InvalidRequest("manual compaction ID is already in use".into()));
            }
            let admission = Arc::new(ManualCompactAdmission::default());
            pending.insert(sub.id.clone(), Arc::downgrade(&admission));
            Some(admission)
        } else {
            None
        };
        self.tx_sub
            .send(QueuedSubmission {
                submission: sub,
                mailbox_admission,
                terminal_cleanup,
                manual_compact,
                preparation_permit,
            })
            .await
            .map_err(|_| CodexErr::InternalAgentDied)?;
        Ok(admission_rx)
    }

    pub(crate) fn cancel_pending_manual_compacts(
        &self,
        turn_id: Option<&str>,
    ) -> (bool, Option<String>) {
        let pending = self.session.manual_compactions.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut cancelled = false;
        let mut claimed = None;
        for (id, admission) in pending.iter() {
            if turn_id.is_none_or(|target| target == id)
                && let Some(admission) = admission.upgrade()
            {
                if admission.cancel() {
                    cancelled = true;
                } else {
                    // Only one dispatch can hold the task-start gate.
                    claimed = Some(id.clone());
                }
            }
        }
        (cancelled, claimed)
    }

    async fn await_mailbox_admission(
        admission_rx: Option<oneshot::Receiver<CodexResult<()>>>,
    ) -> CodexResult<()> {
        if let Some(admission_rx) = admission_rx {
            admission_rx
                .await
                .map_err(|_| CodexErr::InternalAgentDied)??;
        }
        Ok(())
    }
}

/// Generate a core submission ID. App-server exposes submission IDs that
/// create turns as a public-facing turn ID.
///
/// Some use cases take advantage of the fact that these are UUID7 which
/// encodes a timestamp, so think carefully before changing this.
fn new_submission_id() -> String {
    Uuid::now_v7().to_string()
}
