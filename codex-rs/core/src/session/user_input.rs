//! Admitting input into the running turn.

use super::*;
use super::input_receipts::ReceiptKind;
use codex_protocol::protocol::NonSteerableTurnKind;

pub(crate) const THREAD_SHUTTING_DOWN: &str = "the thread is shutting down";

#[derive(Debug, PartialEq)]
pub enum SteerInputError {
    NoActiveTurn(Vec<UserInput>),
    ExpectedTurnMismatch { expected: String, actual: String },
    ActiveTurnNotSteerable { turn_kind: NonSteerableTurnKind },
    EmptyInput,
    IdempotencyConflict,
    ReceiptUnavailable { message: String },
    AdditionalContextUnavailable { message: String },
    PendingInputLimitExceeded { max_items: usize, max_bytes: usize },
}

impl SteerInputError {
    /// The refusal as both the error event and the `turn/steer` response state it.
    pub fn message(&self) -> String {
        match self {
            Self::IdempotencyConflict => {
                "clientUserMessageId was already used with different steering contents".into()
            }
            Self::ReceiptUnavailable { message }
            | Self::AdditionalContextUnavailable { message } => message.clone(),
            Self::NoActiveTurn(_) => "no active turn to steer".into(),
            Self::ExpectedTurnMismatch { expected, actual } => {
                format!("expected active turn id `{expected}` but found `{actual}`")
            }
            Self::ActiveTurnNotSteerable { turn_kind } => {
                let turn_kind_label = match turn_kind {
                    NonSteerableTurnKind::Compact => "compact",
                };
                format!("cannot steer a {turn_kind_label} turn")
            }
            Self::EmptyInput => "input must not be empty".into(),
            Self::PendingInputLimitExceeded { max_items, max_bytes } => format!(
                "pending input limit exceeded (maximum {max_items} items or {max_bytes} bytes)"
            ),
        }
    }

    pub(super) fn to_error_event(&self) -> ErrorEvent {
        let message = self.message();
        match self {
            Self::IdempotencyConflict => ErrorEvent {
                message,
                replay_disposition: None,
                codex_error_info: Some(CodexErrorInfo::BadRequest),
            },
            Self::ReceiptUnavailable { .. } => ErrorEvent {
                message,
                replay_disposition: None,
                codex_error_info: Some(CodexErrorInfo::InternalServerError),
            },
            Self::AdditionalContextUnavailable { .. } => ErrorEvent {
                message,
                replay_disposition: None,
                codex_error_info: Some(CodexErrorInfo::InternalServerError),
            },
            Self::NoActiveTurn(_) => ErrorEvent {
                message,
                replay_disposition: None,
                codex_error_info: Some(CodexErrorInfo::BadRequest),
            },
            Self::ExpectedTurnMismatch { .. } => ErrorEvent {
                message,
                replay_disposition: None,
                codex_error_info: Some(CodexErrorInfo::BadRequest),
            },
            Self::ActiveTurnNotSteerable { turn_kind } => {
                ErrorEvent {
                    message,
                    replay_disposition: None,
                    codex_error_info: Some(CodexErrorInfo::ActiveTurnNotSteerable {
                        turn_kind: *turn_kind,
                    }),
                }
            }
            Self::EmptyInput => ErrorEvent {
                message,
                replay_disposition: None,
                codex_error_info: Some(CodexErrorInfo::BadRequest),
            },
            Self::PendingInputLimitExceeded { .. } => ErrorEvent {
                message,
                replay_disposition: None,
                codex_error_info: Some(CodexErrorInfo::ServerOverloaded),
            },
        }
    }
}

enum SteerKey {
    Client(String),
    Queue(String),
}

impl SteerKey {
    fn parts<'a>(&'a self, turn_id: &'a str) -> (&'a str, &'a str) {
        match self {
            Self::Client(id) => (turn_id, id),
            Self::Queue(id) => (crate::CodexThread::UNKEYED_QUEUE_STEER_SCOPE, id),
        }
    }
}

impl crate::CodexThread {
    // Client steers are scoped to nonempty turn IDs. A queue submission ID
    // is already unique within the thread and must never alias a client key.
    pub const UNKEYED_QUEUE_STEER_SCOPE: &'static str = "";

    pub fn queued_steer_client_id(submission_id: &str) -> String {
        format!("thread-queue:{submission_id}")
    }

    pub async fn steer_unkeyed_queue_input(
        &self,
        input: Vec<UserInput>,
        additional_context: IndexMap<String, AdditionalContextEntry>,
        expected_turn_id: &str,
        submission_id: &str,
        metadata: Option<HashMap<String, String>>,
    ) -> Result<String, SteerInputError> {
        self.codex.session.steer_receipted_input(
            input, additional_context, Some(expected_turn_id),
            SteerKey::Queue(Self::queued_steer_client_id(submission_id)), metadata,
        ).await
    }

    pub fn steer_input_fingerprint(
        input: &[UserInput],
        additional_context: &IndexMap<String, AdditionalContextEntry>,
        metadata: &Option<HashMap<String, String>>,
    ) -> std::io::Result<String> {
        input_receipts::fingerprint(&(input, additional_context, metadata))
    }
}

impl Session {
    /// Inject additional user input into the currently active turn.
    ///
    /// Returns the active turn id when accepted.
    pub async fn steer_input(
        self: &Arc<Self>,
        input: Vec<UserInput>,
        additional_context: IndexMap<String, AdditionalContextEntry>,
        expected_turn_id: Option<&str>,
        client_user_message_id: Option<String>,
        responsesapi_client_metadata: Option<HashMap<String, String>>,
    ) -> Result<String, SteerInputError> {
        let Some(client_id) = client_user_message_id else {
            return self.steer_input_inner(input, additional_context, expected_turn_id,
                None, responsesapi_client_metadata).await;
        };
        self.steer_receipted_input(input, additional_context, expected_turn_id,
            SteerKey::Client(client_id), responsesapi_client_metadata).await
    }

    async fn steer_receipted_input(
        self: &Arc<Self>,
        input: Vec<UserInput>,
        additional_context: IndexMap<String, AdditionalContextEntry>,
        expected_turn_id: Option<&str>,
        key: SteerKey,
        responsesapi_client_metadata: Option<HashMap<String, String>>,
    ) -> Result<String, SteerInputError> {
        // Acceptance outlives an RPC disconnect: once its durable write begins,
        // the same owner must publish pending input or retain it for recovery.
        let session = Arc::clone(self);
        let expected_turn_id = expected_turn_id.map(str::to_owned);
        self.terminal_tasks.spawn(async move {
            session.steer_input_inner(input, additional_context, expected_turn_id.as_deref(),
                Some(key), responsesapi_client_metadata).await
        }).await.map_err(|error| SteerInputError::ReceiptUnavailable {
            message: format!("steering admission task failed: {error}"),
        })?
    }

    async fn find_steer_receipt(
        &self,
        db: &codex_state::StateRuntime,
        scope: &str,
        client_id: &str,
        fingerprint: &str,
    ) -> Result<Option<String>, SteerInputError> {
        let original = db.input_receipt(self.thread_id, ReceiptKind::Steer.as_str(), scope, client_id).await
            .map_err(|error| SteerInputError::ReceiptUnavailable { message: error.to_string() })?;
        match original {
            Some(receipt) if receipt.fingerprint == fingerprint => Ok(Some(receipt.turn_id)),
            Some(_) => Err(SteerInputError::IdempotencyConflict),
            None => Ok(None),
        }
    }

    #[expect(
        clippy::await_holding_invalid_type,
        reason = "steering admission keeps turn identity stable through durable receipt and queue publication"
    )]
    async fn steer_input_inner(
        &self,
        input: Vec<UserInput>,
        additional_context: IndexMap<String, AdditionalContextEntry>,
        expected_turn_id: Option<&str>,
        key: Option<SteerKey>,
        responsesapi_client_metadata: Option<HashMap<String, String>>,
    ) -> Result<String, SteerInputError> {
        let _receipt_gate = if key.is_some() { Some(self.input_receipt_gate.lock().await) } else { None };
        if key.is_some() && self.shutting_down.load(Ordering::Acquire) {
            return Err(SteerInputError::ReceiptUnavailable { message: THREAD_SHUTTING_DOWN.into() });
        }
        let fingerprint = if key.is_some() {
            crate::CodexThread::steer_input_fingerprint(&input, &additional_context, &responsesapi_client_metadata)
                .map_err(|error| SteerInputError::ReceiptUnavailable { message: error.to_string() })?
        } else { String::new() };
        let db = if key.is_some() {
            Some(self.receipt_db().map_err(|error| SteerInputError::ReceiptUnavailable { message: error.to_string() })?)
        } else { None };
        if let (Some(db), Some(key), Some(expected)) = (&db, &key, expected_turn_id) {
            let (scope, client_id) = key.parts(expected);
            if let Some(turn_id) = self.find_steer_receipt(db, scope, client_id, &fingerprint).await? {
                if turn_id != expected {
                    return Err(SteerInputError::IdempotencyConflict);
                }
                return Ok(turn_id);
            }
        }
        let (active_turn_context, target_turn_state, target_task, _preparation_custody) = {
            let active = self.active_turn.lock().await;
            if self.shutting_down.load(Ordering::Acquire) {
                return Err(SteerInputError::ReceiptUnavailable {
                    message: THREAD_SHUTTING_DOWN.into(),
                });
            }
            let Some(active_turn) = active.as_ref() else {
                return Err(SteerInputError::NoActiveTurn(input));
            };
            let Some(active_task) = active_turn.task.as_ref() else {
                return Err(SteerInputError::NoActiveTurn(input));
            };

            let active_turn_id = &active_task.turn_context.sub_id;
            if let Some(expected_turn_id) = expected_turn_id
                && expected_turn_id != active_turn_id
            {
                return Err(SteerInputError::ExpectedTurnMismatch {
                    expected: expected_turn_id.to_string(),
                    actual: active_turn_id.clone(),
                });
            }

            match active_task.kind {
                crate::state::TaskKind::Regular => {}
                crate::state::TaskKind::Compact => {
                    return Err(SteerInputError::ActiveTurnNotSteerable {
                        turn_kind: NonSteerableTurnKind::Compact,
                    });
                }
            }
            if input.is_empty() {
                return Err(SteerInputError::EmptyInput);
            }

            // Keyed requests already run on terminal_tasks. Track inline requests
            // too so shutdown drains artifact preparation before retiring its writer.
            let preparation_custody = key
                .is_none()
                .then(|| self.terminal_tasks.token());
            (
                Arc::clone(&active_task.turn_context),
                Arc::clone(&active_turn.turn_state),
                Arc::clone(&active_task.worker_done),
                preparation_custody,
            )
        };
        let active_turn_id = active_turn_context.sub_id.clone();
        // Generic user submissions infer the scope from the running task.
        // Replay before preparing context or charging queue capacity again.
        if expected_turn_id.is_none()
            && let (Some(db), Some(SteerKey::Client(client_id))) = (&db, &key)
            && let Some(turn_id) = self.find_steer_receipt(db, &active_turn_id, client_id, &fingerprint).await?
        {
            return Ok(turn_id);
        }
        // Recoverable context can wait on artifact I/O; do not block the turn
        // worker or terminal coordinator while preparing it.
        Self::validate_attachments(&input)
            .map_err(|error| SteerInputError::AdditionalContextUnavailable {
                message: error.to_string(),
            })?;
        let additional_context = self
            .recoverable_additional_context(additional_context)
            .await
            .map_err(|error| SteerInputError::AdditionalContextUnavailable {
                message: error.to_string(),
            })?;
        let (receipt, identity) = match key {
            Some(key) => {
                let (scope, client_id) = key.parts(&active_turn_id);
                let mut receipt = codex_state::InputReceipt { kind: ReceiptKind::Steer.as_str().into(), scope: scope.to_owned(),
                    client_id: client_id.to_owned(), fingerprint, turn_id: active_turn_id.clone(), payload: None, repair_only: false };
                let (payload, item_id_suffix) = self.receipt_payload(&receipt, &input, &additional_context)
                    .map_err(|error| SteerInputError::ReceiptUnavailable { message: error.to_string() })?;
                let identity = UserInputIdentity::Receipted(
                    input_receipts::AcceptedInputReceipt::new(receipt.clone(), item_id_suffix),
                );
                receipt.payload = Some(payload);
                (Some(receipt), identity)
            }
            None => (None, UserInputIdentity::Unreceipted(None)),
        };
        let receipt_suffix = identity
            .accepted_receipt()
            .map(|receipt| receipt.item_id_suffix.clone());
        // Preparation can overlap completion or interruption. A reused turn ID
        // does not identify the original turn state or its exact worker.
        let active = self.active_turn.lock().await;
        if self.shutting_down.load(Ordering::Acquire) {
            return Err(SteerInputError::ReceiptUnavailable {
                message: THREAD_SHUTTING_DOWN.into(),
            });
        }
        let Some(active_turn) = active.as_ref() else {
            return Err(SteerInputError::NoActiveTurn(input));
        };
        let Some(active_task) = active_turn.task.as_ref() else {
            return Err(SteerInputError::NoActiveTurn(input));
        };
        if active_task.turn_context.sub_id != active_turn_id {
            return Err(SteerInputError::ExpectedTurnMismatch {
                expected: active_turn_id,
                actual: active_task.turn_context.sub_id.clone(),
            });
        }
        if !Arc::ptr_eq(&active_turn.turn_state, &target_turn_state)
            || !Arc::ptr_eq(&active_task.worker_done, &target_task)
        {
            return Err(SteerInputError::NoActiveTurn(input));
        }

        // Admission and Stop share the active-turn lock. The token travels
        // with both halves even if normal completion wins terminal ownership.
        if active_turn.steering_stop.is_cancelled() {
            return Err(SteerInputError::NoActiveTurn(input));
        }
        let fence = super::input_queue::StartInputFence {
            turn_id: active_turn_id.clone(),
            cancellation: active_turn.steering_stop.child_token(),
        };
        let mut pending_input = vec![TurnInput::AdditionalContext {
            values: additional_context, start_fence: Some(fence.clone()),
        }];
        pending_input.push(TurnInput::UserInput {
            content: input,
            identity,
            start_fence: Some(fence),
        });
        self.input_queue
            .extend_pending_input_and_accept_mailbox_delivery_for_turn_state(
                target_turn_state.as_ref(),
                &pending_input,
                async || {
                    // Shutdown can fence while admission waits on the queue locks.
                    // Once reservation starts, its existing owner must publish it.
                    if self.shutting_down.load(Ordering::Acquire) {
                        return Err(SteerInputError::ReceiptUnavailable {
                            message: THREAD_SHUTTING_DOWN.into(),
                        });
                    }
                    if let (Some(db), Some(receipt)) = (&db, &receipt) {
                        let accepted = db.reserve_input_receipt(self.thread_id, receipt).await
                            .map_err(|error| SteerInputError::ReceiptUnavailable { message: error.to_string() })?;
                        if !accepted
                            && self.find_steer_receipt(
                                db, &receipt.scope, &receipt.client_id, &receipt.fingerprint,
                            ).await?.as_deref() != Some(receipt.turn_id.as_str())
                        {
                            return Err(SteerInputError::IdempotencyConflict);
                        }
                        return Ok(accepted);
                    }
                    Ok(true)
                },
                || {
                    if let Some(suffix) = &receipt_suffix {
                        self.input_queue.remember_input_receipt(suffix);
                    }
                    if let Some(metadata) = responsesapi_client_metadata {
                        active_turn_context
                            .turn_metadata_state
                            .set_responsesapi_client_metadata(metadata);
                    }
                },
            )
            .await?;
        drop(active);
        // Prompt telemetry is emitted once the UserPromptSubmit inspection accepts this
        // input (session/turn/input.rs inspect_inputs), never at steer admission.
        Ok(active_turn_id)
    }
}
