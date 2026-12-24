use super::*;
use super::input_receipts::ReceiptKind;
use codex_protocol::models::LocalImagePreparation;
use codex_protocol::protocol::NonSteerableTurnKind;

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
    pub(super) fn to_error_event(&self) -> ErrorEvent {
        match self {
            Self::IdempotencyConflict => ErrorEvent {
                message: "clientUserMessageId was already used with different steering contents".into(),
                codex_error_info: Some(CodexErrorInfo::BadRequest),
            },
            Self::ReceiptUnavailable { message } => ErrorEvent {
                message: message.clone(),
                codex_error_info: Some(CodexErrorInfo::InternalServerError),
            },
            Self::AdditionalContextUnavailable { message } => ErrorEvent {
                message: message.clone(),
                codex_error_info: Some(CodexErrorInfo::InternalServerError),
            },
            Self::NoActiveTurn(_) => ErrorEvent {
                message: "no active turn to steer".to_string(),
                codex_error_info: Some(CodexErrorInfo::BadRequest),
            },
            Self::ExpectedTurnMismatch { expected, actual } => ErrorEvent {
                message: format!("expected active turn id `{expected}` but found `{actual}`"),
                codex_error_info: Some(CodexErrorInfo::BadRequest),
            },
            Self::ActiveTurnNotSteerable { turn_kind } => {
                let turn_kind_label = match turn_kind {
                    NonSteerableTurnKind::Review => "review",
                    NonSteerableTurnKind::Compact => "compact",
                };
                ErrorEvent {
                    message: format!("cannot steer a {turn_kind_label} turn"),
                    codex_error_info: Some(CodexErrorInfo::ActiveTurnNotSteerable {
                        turn_kind: *turn_kind,
                    }),
                }
            }
            Self::EmptyInput => ErrorEvent {
                message: "input must not be empty".to_string(),
                codex_error_info: Some(CodexErrorInfo::BadRequest),
            },
            Self::PendingInputLimitExceeded {
                max_items,
                max_bytes,
            } => ErrorEvent {
                message: format!(
                    "pending input limit exceeded (maximum {max_items} items or {max_bytes} bytes)"
                ),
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
    pub(crate) async fn response_item_from_user_input(
        &self,
        input: Vec<UserInput>,
    ) -> std::io::Result<ResponseItem> {
        use codex_utils_image::MAX_PROMPT_IMAGE_SOURCE_BYTES;
        // Local images overlap their read and base64 conversion only while the
        // sources in flight together fit the single-file limit, so the raw
        // snapshots alive at once stay within what one maximum-size image
        // already needs. Each source is charged at its observed size before it
        // is read and until its conversion returns.
        const LOCAL_IMAGE_ACQUISITION_WINDOW: usize = 4;
        const SOURCE_BUDGET_UNIT_BYTES: u64 = 1024;
        let source_budget_units =
            (MAX_PROMPT_IMAGE_SOURCE_BYTES as u64).div_ceil(SOURCE_BUDGET_UNIT_BYTES) as u32;
        let source_budget = tokio::sync::Semaphore::new(source_budget_units as usize);
        let mut acquisitions = Vec::new();
        let mut image_index = 0;
        for item in &input {
            if matches!(item, UserInput::Image { .. } | UserInput::LocalImage { .. }) {
                image_index += 1;
            }
            if let UserInput::LocalImage { path, detail } = item {
                let source_budget = &source_budget;
                acquisitions.push(async move {
                    let acquired: std::io::Result<_> = async {
                        let absolute = codex_utils_absolute_path::AbsolutePathBuf::try_from(
                            std::path::absolute(path)?,
                        )
                        .map_err(std::io::Error::other)?;
                        let uri = codex_utils_path_uri::PathUri::from(absolute);
                        let fs = codex_exec_server::LOCAL_FS.as_ref();
                        let metadata = fs.get_metadata(&uri, None).await?;
                        codex_utils_image::validate_image_source(metadata.is_file, metadata.size)?;
                        let units = u32::try_from(metadata.size.div_ceil(SOURCE_BUDGET_UNIT_BYTES))
                            .unwrap_or(source_budget_units)
                            .clamp(1, source_budget_units);
                        let charge = source_budget
                            .acquire_many(units)
                            .await
                            .map_err(std::io::Error::other)?;
                        let bytes = fs
                            .read_file_bounded(&uri, metadata.size as usize, None)
                            .await?
                            .ok_or_else(|| {
                                std::io::Error::new(
                                    std::io::ErrorKind::InvalidData,
                                    "image source changed or exceeded its size limit",
                                )
                            })?;
                        Ok((bytes, charge))
                    }
                    .await;
                    let (acquired, charge) = acquired.map_err(|error| std::io::Error::new(error.kind(),
                        format!("Required image attachment {image_index} at {} could not be read: {error}", path.display())))?;
                    let path = path.clone();
                    let detail = detail.unwrap_or(codex_protocol::models::DEFAULT_IMAGE_DETAIL);
                    let content = tokio::task::spawn_blocking(move || {
                        codex_protocol::models::local_image_content_items_from_acquired_bytes(
                            &path,
                            Ok(acquired),
                            image_index,
                            detail,
                            LocalImagePreparation::Defer,
                        )
                    })
                    .await
                    .map_err(std::io::Error::other)?;
                    drop(charge);
                    Ok::<_, std::io::Error>(content)
                });
            }
        }
        // Results are taken in input order, so the first image that fails in
        // that order still decides the error, as when they were read one by one.
        let mut images = std::collections::VecDeque::new();
        {
            let mut acquired =
                futures::stream::iter(acquisitions).buffered(LOCAL_IMAGE_ACQUISITION_WINDOW);
            while let Some(content) = acquired.next().await {
                images.push_back(content?);
            }
        }
        let response_item = if images.is_empty() {
            ResponseItem::from(ResponseInputItem::from_user_input(
                input,
                LocalImagePreparation::Defer,
            ))
        } else {
        // Keep the original source/detail labels while assembling pure content.
        ResponseItem::from(
            ResponseInputItem::from_user_input_with_local_image_content(
                input,
                |path, index, detail| {
                    // The loop above acquires one snapshot per local image, in input
                    // order; render a missing one as that image's read failure.
                    images.pop_front().unwrap_or_else(|| {
                        codex_protocol::models::local_image_content_items_from_acquired_bytes(
                            path,
                            Err(std::io::Error::other("local image snapshot is unavailable")),
                            index,
                            detail,
                            LocalImagePreparation::Defer,
                        )
                    })
                },
            ),
        )
        };
        // A cold decode runs on the bounded blocking stage, not on this task.
        crate::image_preparation::prepare_required_user_images_async(response_item).await
    }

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
            return Err(SteerInputError::ReceiptUnavailable { message: "the thread is shutting down".into() });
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
                    message: "the thread is shutting down".into(),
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
                message: "the thread is shutting down".into(),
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
                            message: "the thread is shutting down".into(),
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
