//! Durable client submission identities and recovery of accepted, unrecorded input.
use super::*;
use codex_protocol::protocol::TurnStartedEvent;
use codex_state::InputReceipt;
use serde::Deserialize;
use serde::Serialize;
pub(super) use codex_protocol::user_input::InputReceiptKind as ReceiptKind;

#[derive(Serialize, Deserialize)]
struct ReceiptInput {
    input: Vec<UserInput>,
    additional_context: IndexMap<String, AdditionalContextEntry>,
    item_id_suffix: String,
}

/// The storage key and deterministic history ID of an accepted submission.
#[derive(Debug)]
pub(crate) struct AcceptedInputReceipt {
    key: InputReceipt,
    pub(super) item_id_suffix: String,
    pub(super) recorded: std::sync::atomic::AtomicBool,
}

impl AcceptedInputReceipt {
    pub(super) fn is_steer(&self) -> bool {
        self.key.kind == ReceiptKind::Steer.as_str()
    }

    pub(super) fn new(mut key: InputReceipt, item_id_suffix: String) -> Arc<Self> {
        // Do not keep a second serialized copy of the queued prompt or context.
        key.payload = None;
        Arc::new(Self { key, item_id_suffix, recorded: Default::default() })
    }
}

impl PartialEq for AcceptedInputReceipt {
    fn eq(&self, other: &Self) -> bool {
        self.key.kind == other.key.kind
            && self.key.scope == other.key.scope
            && self.key.client_id == other.key.client_id
            && self.key.turn_id == other.key.turn_id
            && self.item_id_suffix == other.item_id_suffix
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum UserInputIdentity {
    // An internal or legacy submission can carry a UI client ID without having
    // passed durable receipt admission.
    Unreceipted(Option<String>),
    Receipted(Arc<AcceptedInputReceipt>),
}

impl UserInputIdentity {
    pub(crate) fn client_id(&self) -> Option<&str> {
        match self {
            Self::Unreceipted(client_id) => client_id.as_deref(),
            Self::Receipted(receipt) => Some(receipt.key.client_id.as_str()),
        }
    }

    pub(super) fn is_receipted_steering(&self) -> bool {
        self.accepted_receipt().is_some_and(AcceptedInputReceipt::is_steer)
    }

    pub(super) fn accepted_receipt(&self) -> Option<&AcceptedInputReceipt> {
        match self {
            Self::Unreceipted(_) => None,
            Self::Receipted(receipt) => Some(receipt.as_ref()),
        }
    }
}

pub(super) fn fingerprint(value: &impl Serialize) -> std::io::Result<String> {
    fn canonicalize(value: &mut Value) {
        match value {
            Value::Object(map) => {
                for value in map.values_mut() { canonicalize(value); }
                let mut values = std::mem::take(map).into_iter().collect::<Vec<_>>();
                values.sort_by(|a, b| a.0.cmp(&b.0));
                map.extend(values);
            }
            Value::Array(values) => values.iter_mut().for_each(canonicalize),
            _ => {}
        }
    }
    let mut value = serde_json::to_value(value).map_err(std::io::Error::other)?;
    canonicalize(&mut value);
    Ok(hex::encode(Sha256::digest(serde_json::to_vec(&value).map_err(std::io::Error::other)?)))
}

fn receipt_item_id(suffix: &str) -> ResponseItemId {
    ResponseItemId::with_suffix(crate::event_mapping::USER_INPUT_ITEM_ID_BASE, suffix)
}

const RECOVERED_STEER_PREFIX: &str = "recovered_steer_";

fn recovered_steer_notice(item: &RolloutItem) -> Option<(&ItemCompletedEvent, &str, &str)> {
    let RolloutItem::EventMsg(EventMsg::ItemCompleted(event)) = item else { return None };
    let TurnItem::AgentMessage(message) = &event.item else { return None };
    if !message.id.starts_with(RECOVERED_STEER_PREFIX) {
        return None;
    }
    let [codex_protocol::items::AgentMessageContent::Text { text }] = message.content.as_slice() else {
        return None;
    };
    Some((event, message.id.as_str(), text.as_str()))
}

pub(super) fn restore_interrupted_steer_artifacts(state: &mut SessionState, history: &[RolloutItem]) {
    let mut notices = history.iter().filter_map(recovered_steer_notice).peekable();
    if notices.peek().is_some() {
        let mut snapshot = state.tool_history_state();
        snapshot.pin_interrupted_steer_artifacts(notices.map(|(_, _, notice)| notice));
        state.set_tool_history_state(snapshot);
    }
}

impl Session {
    pub(crate) async fn reject_unaccepted_start_receipt(&self, turn_id: &str) -> CodexResult<()> {
        self.receipt_db()?.reject_unaccepted_start_receipt(self.thread_id, turn_id)
            .await.map_err(std::io::Error::other)?;
        Ok(())
    }
    pub(crate) async fn cancel_turn_receipts(&self, turn_id: &str) -> CodexResult<()> {
        // Optional-state fallback remains usable for ordinary submissions. An
        // explicit durable identity could not have been admitted in this mode.
        if self.state_db().is_none() { return Ok(()); }
        let _gate = self.input_receipt_gate.lock().await;
        if let Some(state) = self.input_queue.cancellation_state(&self.active_turn, turn_id).await {
            return self.revoke_pending_turn_input(turn_id, &state).await;
        }
        self.receipt_db()?.cancel_turn_input_receipts(self.thread_id, turn_id).await.map_err(std::io::Error::other)?;
        Ok(())
    }
    pub(crate) async fn revoke_pending_turn_input(
        &self,
        turn_id: &str,
        turn_state: &tokio::sync::Mutex<crate::state::TurnState>,
    ) -> CodexResult<()> {
        let Some(db) = self.state_db() else { return Ok(()) };
        let mut steers = self.input_queue.unrecorded_steers(turn_state).await;
        if !steers.is_empty() {
            // A dropped recorder waiter can leave its shielded append with
            // the history owner. Do not erase its pending UI projection.
            let state = self.state.lock().await;
            let recorded = state.history.raw_items().iter()
                .filter_map(|item| item.id().map(|id| id.as_str())).collect::<HashSet<_>>();
            steers.retain(|receipt| !recorded.contains(receipt_item_id(&receipt.item_id_suffix).as_str()));
        }
        let keys = steers.iter().map(|receipt| &receipt.key).collect::<Vec<_>>();
        db.cancel_pending_turn_input(self.thread_id, turn_id, &keys).await.map_err(std::io::Error::other)?;
        for receipt in steers {
            self.note_input_receipt_consumed(&receipt.key, &receipt.item_id_suffix);
        }
        Ok(())
    }

    pub(super) fn receipt_db(&self) -> std::io::Result<state_integration::StateDbHandle> {
        self.state_db().ok_or_else(|| std::io::Error::other("durable client submission identities require the state database"))
    }

    pub(crate) async fn find_start_receipt(&self, client_id: &str, fingerprint: &str) -> CodexResult<Option<String>> {
        let receipt = self.receipt_db()?.input_receipt(self.thread_id, ReceiptKind::Start.as_str(), "", client_id)
            .await.map_err(std::io::Error::other)?;
        if let Some(receipt) = receipt {
            if receipt.fingerprint.is_empty() {
                return Err(CodexErr::InvalidRequest(
                    "clientUserMessageId was previously admitted but its request fingerprint could not be recovered; inspect the existing turn before submitting new work".into(),
                ));
            }
            if receipt.fingerprint != fingerprint {
                return Err(CodexErr::InvalidRequest("clientUserMessageId was already used with different turn/start contents".into()));
            }
            return Ok(Some(receipt.turn_id));
        }
        Ok(None)
    }

    pub(crate) async fn reserve_start_receipt(&self, client_id: &str, fingerprint: &str, turn_id: &str) -> CodexResult<String> {
        self.reserve_start_receipt_with_mode(client_id, fingerprint, turn_id, /*replay_only*/ false).await
    }

    #[expect(
        clippy::await_holding_invalid_type,
        reason = "Serialize receipt lookup and reservation for one client submission identity"
    )]
    pub(crate) async fn reserve_start_receipt_with_mode(&self, client_id: &str, fingerprint: &str, turn_id: &str, replay_only: bool) -> CodexResult<String> {
        let _gate = self.input_receipt_gate.lock().await;
        if let Some(original) = self.find_start_receipt(client_id, fingerprint).await? { return Ok(original); }
        let receipt = InputReceipt { kind: ReceiptKind::Start.as_str().into(), scope: String::new(), client_id: client_id.into(),
            fingerprint: fingerprint.into(), turn_id: turn_id.into(), payload: None, repair_only: false };
        let db = self.receipt_db()?;
        let inserted = if replay_only {
            db.insert_input_replay_alias(self.thread_id, &receipt).await
        } else {
            db.reserve_input_receipt(self.thread_id, &receipt).await
        }.map_err(std::io::Error::other)?;
        if inserted {
            tracing::debug!(target: "codex_input_custody", phase = "reserved", thread_id = %self.thread_id, turn_id, receipt_kind = ReceiptKind::Start.as_str(), "input custody boundary");
            Ok(turn_id.into())
        } else {
            self.find_start_receipt(client_id, fingerprint).await?.ok_or_else(|| CodexErr::Fatal("input receipt disappeared".into()))
        }
    }

    pub(super) async fn accept_start_receipt(
        &self,
        turn_id: &str,
        client_id: Option<&str>,
        input: &[UserInput],
        additional_context: &IndexMap<String, AdditionalContextEntry>,
    ) -> CodexResult<Option<Arc<AcceptedInputReceipt>>> {
        let Some(client_id) = client_id else { return Ok(None); };
        let db = self.receipt_db()?;
        let Some(receipt) = db.input_receipt(self.thread_id, ReceiptKind::Start.as_str(), "", client_id).await.map_err(std::io::Error::other)? else { return Ok(None); };
        if receipt.turn_id != turn_id {
            return Err(CodexErr::InvalidRequest("client submission already belongs to another turn".into()));
        }
        let (payload, item_id_suffix) = self.receipt_payload(&receipt, input, additional_context)?;
        db.accept_input_receipt(self.thread_id, ReceiptKind::Start.as_str(), "", client_id, turn_id, &payload).await.map_err(std::io::Error::other)?;
        tracing::debug!(target: "codex_input_custody", phase = "accepted", thread_id = %self.thread_id, turn_id, payload_bytes = payload.len(), "input custody boundary");
        self.input_queue.remember_input_receipt(&item_id_suffix);
        Ok(Some(AcceptedInputReceipt::new(receipt, item_id_suffix)))
    }

    // Cold recovery must derive the same item identity without the request payload.
    fn receipt_item_suffix(
        &self,
        kind: &str,
        scope: &str,
        client_id: &str,
    ) -> std::io::Result<String> {
        codex_protocol::user_input::input_receipt_suffix(self.thread_id, kind, scope, client_id)
    }

    pub(super) fn receipt_payload(
        &self,
        receipt: &InputReceipt,
        input: &[UserInput],
        additional_context: &IndexMap<String, AdditionalContextEntry>,
    ) -> std::io::Result<(String, String)> {
        let item_id_suffix =
            self.receipt_item_suffix(&receipt.kind, &receipt.scope, &receipt.client_id)?;
        let payload = serde_json::to_string(&ReceiptInput {
            input: input.to_vec(),
            additional_context: additional_context.clone(),
            item_id_suffix: item_id_suffix.clone(),
        }).map_err(std::io::Error::other)?;
        Ok((payload, item_id_suffix))
    }

    // No model record is owed on rejection. The durable key, not a rollout
    // flush or the result of inspecting a later prompt, is the disposition.
    pub(super) async fn reject_input(self: &Arc<Self>, identity: &UserInputIdentity) -> std::io::Result<()> {
        let UserInputIdentity::Receipted(receipt) = identity else { return Ok(()) };
        let receipt = Arc::clone(receipt);
        let session = Arc::clone(self);
        self.terminal_tasks.spawn(async move {
            session.receipt_db()?.consume_input_receipt(session.thread_id, &receipt.key)
                .await.map_err(std::io::Error::other)?;
            session.note_input_receipt_consumed(&receipt.key, &receipt.item_id_suffix);
            Ok::<_, std::io::Error>(())
        }).await.map_err(std::io::Error::other)?
    }

    pub(super) async fn complete_accepted_input_receipt(&self, receipt: &AcceptedInputReceipt) -> std::io::Result<()> {
        let AcceptedInputReceipt {
            key: receipt,
            item_id_suffix: suffix,
            ..
        } = receipt;
        // Never mark consumed before the corresponding model-visible history is
        // on stable storage; recovery also recognizes its deterministic item ID.
        self.live_thread().flush_durable().await.map_err(std::io::Error::other)?;
        tracing::debug!(target: "codex_input_custody", phase = "rollout_barrier", thread_id = %self.thread_id, turn_id = %receipt.turn_id, receipt_kind = %receipt.kind, "input custody boundary");
        self.receipt_db()?.consume_input_receipt(self.thread_id, receipt).await.map_err(std::io::Error::other)?;
        self.note_input_receipt_consumed(receipt, suffix);
        Ok(())
    }

    fn note_input_receipt_consumed(&self, receipt: &InputReceipt, suffix: &str) {
        tracing::debug!(target: "codex_input_custody", phase = "consumed", thread_id = %self.thread_id, turn_id = %receipt.turn_id, receipt_kind = %receipt.kind, "input custody boundary");
        self.input_queue.forget_input_receipt(suffix);
    }

    /// Settle receipts whose history records are already appended: one rollout
    /// durability barrier, then one commit consuming all of them.
    async fn complete_input_receipts(&self, receipts: &[(InputReceipt, String)]) -> std::io::Result<()> {
        if receipts.is_empty() { return Ok(()); }
        // Never mark consumed before the corresponding model-visible history is
        // on stable storage. This barrier covers every record appended so far.
        self.live_thread().flush_durable().await.map_err(std::io::Error::other)?;
        tracing::debug!(target: "codex_input_custody", phase = "rollout_barrier", thread_id = %self.thread_id, receipt_count = receipts.len(), "input custody boundary");
        let keys = receipts.iter().map(|(receipt, _)| receipt).collect::<Vec<_>>();
        self.receipt_db()?.consume_input_receipts(self.thread_id, &keys).await.map_err(std::io::Error::other)?;
        for (receipt, suffix) in receipts {
            self.note_input_receipt_consumed(receipt, suffix);
        }
        Ok(())
    }

    pub(super) async fn pending_receipts_for_reconstruction(&self) -> std::io::Result<Vec<InputReceipt>> {
        let Some(db) = self.state_db() else { return Ok(Vec::new()) };
        let pending = db.pending_input_receipts(self.thread_id).await.map_err(std::io::Error::other)?;
        if pending.iter().any(|receipt| receipt.payload.is_some()) {
            // History replacement prunes unreachable origins before receipt
            // reconciliation can install the interrupted-input archive.
            let mut state = self.state.lock().await;
            let mut snapshot = state.tool_history_state();
            snapshot.pin_pending_context_sources(pending.iter().filter_map(|receipt| receipt.payload.as_deref()));
            state.set_tool_history_state(snapshot);
        }
        Ok(pending)
    }

    pub(super) async fn reconcile_input_receipts(
        &self,
        history: &[RolloutItem],
        turn_context: &TurnContext,
        pending: Vec<InputReceipt>,
    ) -> std::io::Result<()> {
        // A queued startup event has no listener if initialization later fails.
        // The durable lifecycle item is visible on later resumes only if its
        // turn exists. Project orphan notices from that same item on every
        // resume; never synthesize a turn or depend on a consumed DB payload.
        let notices = history.iter().filter_map(recovered_steer_notice)
            .filter(|(event, _, _)| event.thread_id == self.thread_id
                && !history.iter().any(|item| matches!(item,
                    RolloutItem::EventMsg(EventMsg::TurnStarted(start)) if start.turn_id == event.turn_id
                )))
            .map(|(_, id, notice)| (id.to_owned(), notice.to_owned()))
            .collect::<IndexMap<_, _>>();
        if self.state_db().is_none() {
            return self.publish_interrupted_steer_notices(turn_context, notices).await;
        }
        let mut completed = Vec::new();
        let scanned = self.scan_pending_input_receipts(history, turn_context, &mut completed, notices, pending).await;
        // A failed scan still settles the receipts it finished, as each
        // per-receipt barrier did; the scan's own error is reported first.
        let settled = self.complete_input_receipts(&completed).await;
        if scanned.is_err()
            && let Err(error) = &settled
        {
            // Only the scan's error is returned below; keep this one visible.
            tracing::warn!(thread_id = %self.thread_id, %error, "settling recovered input receipts failed after a failed recovery scan");
        }
        let recovered_input = scanned?;
        settled?;
        // The queue's restoration API prepends one older batch. Preserve the
        // database admission order within that batch rather than reversing it.
        self.input_queue.restore_receipted_startup_input(recovered_input).await;
        Ok(())
    }

    // Older steers may predate stricter attachment projection, or have
    // crashed before image decoding. Only inspect immutable submitted bytes;
    // never read a local image path during cold reconciliation.
    async fn steer_can_be_restored(&self, input: &[UserInput]) -> std::io::Result<bool> {
        if input.is_empty() || Self::validate_attachments(input).is_err() {
            return Ok(false);
        }
        let inline = input.iter().filter(|item| matches!(item, UserInput::Image { .. }))
            .cloned().collect::<Vec<_>>();
        if !inline.is_empty()
            && let Err(error) = self.response_item_from_user_input(inline).await
        {
            if error.kind() == std::io::ErrorKind::InvalidInput {
                return Ok(false);
            }
            return Err(error);
        }
        Ok(true)
    }

    /// Append recovery history for pending receipts in admission order. Receipts
    /// ready for consumption are returned in `completed`, not consumed here.
    async fn scan_pending_input_receipts(
        &self,
        history: &[RolloutItem],
        turn_context: &TurnContext,
        completed: &mut Vec<(InputReceipt, String)>,
        mut notices: IndexMap<String, String>,
        pending: Vec<InputReceipt>,
    ) -> std::io::Result<Vec<(String, Vec<TurnInput>)>> {
        let db = self.receipt_db()?;
        // The state DB may have been replaced after corruption. Match the
        // original start identity, not a steer, copied fork or arbitrary client ID.
        // The rollout proves admission, not the full submission fingerprint.
        let mut starts = Vec::new();
        for item in history {
            let RolloutItem::EventMsg(EventMsg::ItemCompleted(event)) = item else { continue };
            let TurnItem::UserMessage(user) = &event.item else { continue };
            let Some(client_id) = &user.client_id else { continue };
            if event.thread_id != self.thread_id { continue }
            let suffix = self.receipt_item_suffix(ReceiptKind::Start.as_str(), "", client_id)?;
            if user.id == receipt_item_id(&suffix).as_str() {
                starts.push((client_id.as_str(), event.turn_id.as_str()));
            }
        }
        db.fence_recovered_starts(self.thread_id, &starts).await.map_err(std::io::Error::other)?;
        let recorded = history.iter().filter_map(|item| match item {
            RolloutItem::ResponseItem(item) => item.id().map(ToString::to_string), _ => None,
        }).collect::<HashSet<_>>();
        let aborted = history.iter().filter_map(|item| match item {
            RolloutItem::EventMsg(EventMsg::TurnAborted(event)) => event.turn_id.clone(), _ => None,
        }).collect::<HashSet<_>>();
        let cancelled = history.iter().filter_map(|item| match item {
            RolloutItem::EventMsg(EventMsg::TurnAborted(event))
                if event.reason != TurnAbortReason::ProcessLost => event.turn_id.clone(),
            _ => None,
        }).collect::<HashSet<_>>();
        let mut recovered_input = Vec::new();
        // A startup-only warning has no listener if a later receipt fails.
        // Keep its receipt retryable until the complete scan succeeds.
        let mut notified = Vec::new();
        for receipt in pending {
            let mut migrated = false;
            let payload = receipt.payload.as_deref().map(|data| {
                codex_protocol::user_input::decode_stored_input::<ReceiptInput>(data, |value| {
                    migrated = codex_protocol::user_input::discard_retired_selections(value.get_mut("input"));
                    migrated
                })
            }).transpose().map_err(std::io::Error::other)?;
            // A crash between recording model input and completing its UI
            // item must not consume the only remaining copy of text spans.
            // Recovered steering can belong to a later turn than admission.
            if let Some(input) = payload.as_ref() {
                let id = receipt_item_id(&input.item_id_suffix).to_string();
                if recorded.contains(&id)
                    && let Some(owner) = history.iter().find_map(|entry| match entry {
                        RolloutItem::ResponseItem(item @ ResponseItem::Message { role, .. })
                            if role == "user" && item.id().is_some_and(|value| value.to_string() == id) =>
                                Some(item.turn_id().unwrap_or(&receipt.turn_id)),
                        _ => None,
                    })
                    && !history.iter().any(|entry| matches!(entry,
                        RolloutItem::EventMsg(EventMsg::ItemCompleted(event))
                            if event.turn_id == owner && matches!(&event.item, TurnItem::UserMessage(user) if user.id == id)
                    ))
                {
                    let projected = match self.preserve_input_attachments(input.input.clone()).await {
                        Ok(projected) => projected,
                        // Legacy inputs can exceed the current locator budget.
                        // This is UI repair only, not a new model admission.
                        Err(CodexErr::InvalidRequest(_)) => input.input.clone(),
                        Err(error) => return Err(std::io::Error::other(error)),
                    };
                    let mut user = UserMessageItem::new(&projected);
                    user.id = id;
                    user.client_id = Some(receipt.client_id.clone());
                    self.persist_rollout_items_ordered(&[RolloutItem::EventMsg(
                        EventMsg::ItemCompleted(ItemCompletedEvent {
                            thread_id: self.thread_id,
                            turn_id: owner.to_owned(),
                            item: TurnItem::UserMessage(user),
                            completed_at_ms: now_unix_timestamp_ms(),
                        }),
                    )]).await?;
                }
            }
            // Stop can race an ordered append. A revoked steer can repair
            // the matching UI item above, but cannot be admitted or replayed.
            if receipt.repair_only {
                if let Some(payload) = payload {
                    completed.push((InputReceipt { payload: None, ..receipt }, payload.item_id_suffix));
                }
                continue;
            }
            let start = receipt.kind == ReceiptKind::Start.as_str();
            // A legacy context-only start had no prompt to record. Do not
            // synthesize a user boundary for an already completed turn.
            let context_only = start && !migrated
                && payload.as_ref().is_some_and(|payload| payload.input.is_empty())
                && history.iter().any(|item| matches!(item,
                    RolloutItem::EventMsg(EventMsg::TurnComplete(event)) if event.turn_id == receipt.turn_id));
            // A retired-only or permanently invalid steer owns its identity
            // and context, but neither may run alone in a successor turn.
            if let Some(payload) = payload.as_ref()
                && !context_only
                && (start || (!cancelled.contains(&receipt.turn_id)
                    && !recorded.contains(receipt_item_id(&payload.item_id_suffix).as_str())
                    && !self.steer_can_be_restored(&payload.input).await?))
            {
                let id = receipt_item_id(&payload.item_id_suffix);
                let recovery_id = format!("{RECOVERED_STEER_PREFIX}{}", payload.item_id_suffix);
                if !start
                    && let Some((_, _, notice)) = history.iter().filter_map(recovered_steer_notice)
                        .find(|(event, id, _)| event.thread_id == self.thread_id
                            && event.turn_id == receipt.turn_id && *id == recovery_id)
                {
                    notices.insert(recovery_id, notice.to_owned());
                    notified.push((InputReceipt { payload: None, ..receipt }, payload.item_id_suffix.clone()));
                    continue;
                } else if !recorded.contains(&id.to_string()) {
                    // Preserve the accepted source without resampling it or
                    // re-reading mutable local attachments. The existing
                    // artifact owner retains the exact prompt/context and
                    // the existing item lifecycle exposes its disposition.
                    let original: serde_json::Value = serde_json::from_str(
                        receipt.payload.as_deref().unwrap_or_default(),
                    ).map_err(std::io::Error::other)?;
                    let recovery = self.retain_context_source("interrupted_input", serde_json::json!({
                        "turn_id": receipt.turn_id, "client_id": receipt.client_id,
                        "input": original["input"], "additional_context": payload.additional_context,
                    })).await.map_err(std::io::Error::other)?;
                    self.flush_tool_history_persistence().await.map_err(std::io::Error::other)?;
                    tracing::debug!(target: "codex_input_custody", phase = "recovery_artifact_checkpoint", thread_id = %self.thread_id, turn_id = %receipt.turn_id, "input custody boundary");
                    let notice = format!("Accepted submission for turn {} was interrupted before recording and has not been re-admitted or executed by recovery. Its exact prompt and context are retained at /items/input and /items/additional_context. Do not resume it without an explicit user request. Preserve each source's original authority. {recovery}", receipt.turn_id);
                    if !start {
                        // An informational lifecycle item attaches to the original
                        // turn. Never append a new user boundary after ProcessLost.
                        let message = codex_protocol::items::AgentMessageItem {
                            id: recovery_id.clone(),
                            content: vec![codex_protocol::items::AgentMessageContent::Text { text: notice.clone() }],
                            phase: Some(codex_protocol::models::MessagePhase::Commentary),
                            interruption: None,
                        };
                        self.persist_rollout_items_ordered(&[RolloutItem::EventMsg(
                            EventMsg::ItemCompleted(ItemCompletedEvent {
                                thread_id: self.thread_id,
                                turn_id: receipt.turn_id.clone(),
                                item: TurnItem::AgentMessage(message),
                                completed_at_ms: now_unix_timestamp_ms(),
                            }),
                        )]).await?;
                        notices.insert(recovery_id, notice);
                        notified.push((InputReceipt { payload: None, ..receipt }, payload.item_id_suffix.clone()));
                        continue;
                    }
                    let mut user_item = UserMessageItem::new(&payload.input);
                    if !matches!(Self::validate_attachments(&payload.input), Ok(false)) {
                        // The notice already points at the exact accepted input.
                        for item in &mut user_item.content {
                            if let UserInput::LocalPath { content, .. } = item {
                                content.clear();
                            }
                        }
                    }
                    user_item.id = id.to_string();
                    user_item.client_id = Some(receipt.client_id.clone());
                    user_item.content.push(UserInput::Text { text: notice.clone(), text_elements: Vec::new() });
                    let response = ResponseItem::Message {
                        id: Some(id), role: "user".to_string(),
                        content: vec![codex_protocol::models::ContentItem::InputText { text: notice }],
                        phase: None, internal_chat_message_metadata_passthrough: None,
                    };
                    let mut records = Vec::new();
                    if !history.iter().any(|item| matches!(item, RolloutItem::EventMsg(EventMsg::TurnStarted(event)) if event.turn_id == receipt.turn_id)) {
                        records.push(RolloutItem::EventMsg(EventMsg::TurnStarted(TurnStartedEvent {
                            turn_id: receipt.turn_id.clone(), trace_id: None, started_at: None,
                            model_context_window: turn_context.model_context_window(),
                        })));
                    }
                    // Put the visible item before its deterministic response
                    // marker: even a prefix-only crash cannot consume the
                    // receipt before its visible recovery item is durable.
                    records.push(RolloutItem::EventMsg(EventMsg::ItemCompleted(ItemCompletedEvent {
                        thread_id: self.thread_id, turn_id: receipt.turn_id.clone(),
                        item: TurnItem::UserMessage(user_item), completed_at_ms: now_unix_timestamp_ms(),
                    })));
                    records.push(RolloutItem::ResponseItem(response.clone()));
                    self.persist_rollout_items_ordered(&records).await?;
                    tracing::debug!(target: "codex_input_custody", phase = "recovery_append", thread_id = %self.thread_id, turn_id = %receipt.turn_id, item_count = records.len(), "input custody boundary");
                    self.state.lock().await.record_items(std::slice::from_ref(&response), turn_context.model_info.truncation_policy.into());
                }
            }
            if start {
                // Process loss cannot be interpreted as a request to launch the
                // logical submission again. Close an unresolved reserved start
                // under its original ID; callers can intentionally submit new
                // work with a distinct ID after observing this interruption.
                if !aborted.contains(&receipt.turn_id) {
                    let terminal = self.live_thread().terminal_event(&receipt.turn_id, false)
                        .await.map_err(std::io::Error::other)?;
                    if terminal.is_none() {
                        self.persist_rollout_items_ordered(&[RolloutItem::EventMsg(EventMsg::TurnAborted(TurnAbortedEvent {
                            turn_id: Some(receipt.turn_id.clone()), reason: TurnAbortReason::ProcessLost,
                            completed_at: None, duration_ms: None, timing: None,
                        }))]).await?;
                    }
                }
                completed.push((
                    InputReceipt { payload: None, ..receipt },
                    payload.map_or_else(String::new, |payload| payload.item_id_suffix),
                ));
                continue;
            }
            let Some(payload) = payload else { continue; };
            let item_id = receipt_item_id(&payload.item_id_suffix).to_string();
            if recorded.contains(&item_id) || cancelled.contains(&receipt.turn_id) || payload.input.is_empty() {
                completed.push((InputReceipt { payload: None, ..receipt }, payload.item_id_suffix));
            } else {
                let identity = UserInputIdentity::Receipted(AcceptedInputReceipt::new(
                    receipt,
                    payload.item_id_suffix.clone(),
                ));
                recovered_input.push((payload.item_id_suffix, vec![
                    TurnInput::AdditionalContext { values: payload.additional_context, start_fence: None },
                    TurnInput::UserInput { content: payload.input, identity, start_fence: None },
                ]));
            }
        }
        self.publish_interrupted_steer_notices(turn_context, notices).await?;
        completed.extend(notified);
        Ok(recovered_input)
    }

    async fn publish_interrupted_steer_notices(
        &self,
        turn_context: &TurnContext,
        notices: IndexMap<String, String>,
    ) -> std::io::Result<()> {
        if !notices.is_empty() {
            // Newly archived lifecycle items were not in the reconstruction
            // snapshot. Keep their exact origins live across compaction too.
            {
                let mut state = self.state.lock().await;
                let mut snapshot = state.tool_history_state();
                snapshot.pin_interrupted_steer_artifacts(notices.values().map(String::as_str));
                state.set_tool_history_state(snapshot);
            }
            // Cold resume takes its history snapshot before reconciliation.
            // Use one required startup slot for all locators, even for orphan
            // steers, and leave their receipts pending if publication fails.
            let mut published = None;
            let event = codex_protocol::protocol::Event {
                id: turn_context.sub_id.clone(),
                msg: EventMsg::Warning(codex_protocol::protocol::WarningEvent {
                    message: notices.into_values().collect::<Vec<_>>().join("\n"),
                }),
            };
            self.deliver_event_raw_with_receipt(event, Some(&mut published)).await;
            if published.is_none() {
                return Err(std::io::Error::other("interrupted input notices were not published"));
            }
        }
        Ok(())
    }
}
