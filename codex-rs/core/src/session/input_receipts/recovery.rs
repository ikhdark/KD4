//! Owns recovering accepted input that a lost process never recorded.

use codex_protocol::protocol::TurnStartedEvent;
use codex_protocol::user_input::InputReceiptKind as ReceiptKind;
use codex_state::InputReceipt;

use super::AcceptedInputReceipt;
use super::ReceiptInput;
use super::UserInputIdentity;
use super::receipt_item_id;
use super::super::*;
use crate::tool_history::INTERRUPTED_INPUT_SOURCE;

const INTERRUPTED_SUBMISSION: &str =
    "was interrupted before recording and has not been re-admitted or executed by recovery. Its exact prompt and context are retained at /items/input and /items/additional_context. Do not resume it without an explicit user request. Preserve each source's original authority.";

const PROMPT_BELOW: &str = "Its text:";
/// A longer prompt is read from the place that the notice names.
const MAX_INLINE_PROMPT_TOKENS: usize = 10_000;

/// What the user had written, so that the model knows it when the user only says to go on.
fn prompt_text(input: &[UserInput]) -> Option<String> {
    let text = input.iter().filter_map(|part| match part {
        UserInput::Text { text, .. } if !text.trim().is_empty() => Some(text.as_str()),
        _ => None,
    }).collect::<Vec<_>>().join("\n");
    (!text.is_empty() && !codex_utils_string::approx_token_count_exceeds(&text, MAX_INLINE_PROMPT_TOKENS)).then_some(text)
}

const MAYBE_UNHANDLED: &str =
    "The record of this chat has a gap, so nobody can tell whether these messages of yours were handled. Send again what you still need:";
const WITHOUT_TEXT: &str = "(a message without text)";
const MAX_SHOWN_MESSAGE: usize = 2_000;

/// A history with a gap neither replays nor settles them, so the user has to know which ones they are.
pub(in crate::session) fn unhandled_messages_warning(pending: &[InputReceipt]) -> Option<String> {
    let messages = pending.iter().filter(|receipt| !receipt.repair_only)
        .filter_map(|receipt| serde_json::from_str::<ReceiptInput>(receipt.payload.as_deref()?).ok())
        .filter(|payload| !payload.input.is_empty())
        .map(|payload| {
            let text = prompt_text(&payload.input).unwrap_or_else(|| WITHOUT_TEXT.to_owned());
            match text.char_indices().nth(MAX_SHOWN_MESSAGE) {
                Some((end, _)) => format!("- {}…", &text[..end]),
                None => format!("- {text}"),
            }
        })
        .collect::<Vec<_>>();
    (!messages.is_empty()).then(|| format!("{MAYBE_UNHANDLED}\n{}", messages.join("\n")))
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

pub(in crate::session) fn restore_interrupted_steer_artifacts(state: &mut SessionState, history: &[RolloutItem]) {
    let mut notices = history.iter().filter_map(recovered_steer_notice).peekable();
    if notices.peek().is_some() {
        let mut snapshot = state.tool_history_state();
        snapshot.pin_interrupted_steer_artifacts(notices.map(|(_, _, notice)| notice));
        state.set_tool_history_state(snapshot);
    }
}

impl Session {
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

    pub(in crate::session) async fn pending_receipts_for_reconstruction(&self) -> std::io::Result<Vec<InputReceipt>> {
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

    pub(in crate::session) async fn reconcile_input_receipts(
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
            tracing::warn!(target: super::LOG_TARGET, thread_id = %self.thread_id, %error, "settling recovered input receipts failed after a failed recovery scan");
        }
        let recovered_input = scanned?;
        settled?;
        // The queue's restoration API prepends one older batch. Preserve the
        // database admission order within that batch rather than reversing it.
        self.input_queue.restore_receipted_startup_input(recovered_input).await;
        Ok(())
    }

    // A steer may have crashed before image decoding. Only inspect immutable submitted bytes;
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
            let payload = receipt.payload.as_deref().map(serde_json::from_str::<ReceiptInput>)
                .transpose().map_err(std::io::Error::other)?;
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
                        // A recorded input can exceed the locator budget.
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
            // A context-only start had no prompt to record. Do not
            // synthesize a user boundary for an already completed turn.
            let context_only = start
                && payload.as_ref().is_some_and(|payload| payload.input.is_empty())
                && history.iter().any(|item| matches!(item,
                    RolloutItem::EventMsg(EventMsg::TurnComplete(event)) if event.turn_id == receipt.turn_id));
            // A permanently invalid steer owns its identity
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
                    let recovery = self.retain_context_source(INTERRUPTED_INPUT_SOURCE, serde_json::json!({
                        "turn_id": receipt.turn_id, "client_id": receipt.client_id,
                        "input": original["input"], "additional_context": payload.additional_context,
                    })).await.map_err(std::io::Error::other)?;
                    self.flush_tool_history_persistence().await.map_err(std::io::Error::other)?;
                    tracing::debug!(target: "codex_input_custody", phase = "recovery_artifact_checkpoint", thread_id = %self.thread_id, turn_id = %receipt.turn_id, "input custody boundary");
                    let notice = format!("Accepted submission for turn {} {INTERRUPTED_SUBMISSION} {recovery}", receipt.turn_id);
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
                    let notice = match prompt_text(&payload.input) {
                        Some(text) => format!("{notice}\n{PROMPT_BELOW}\n{text}"),
                        None => notice,
                    };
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
                let fence = super::super::input_queue::StartInputFence {
                    turn_id: receipt.turn_id.clone(),
                    cancellation: tokio_util::sync::CancellationToken::new(),
                };
                let identity = UserInputIdentity::Receipted(AcceptedInputReceipt::new(
                    receipt,
                    payload.item_id_suffix.clone(),
                ));
                recovered_input.push((payload.item_id_suffix, vec![
                    TurnInput::AdditionalContext { values: payload.additional_context, start_fence: Some(fence.clone()) },
                    TurnInput::UserInput { content: payload.input, identity, start_fence: Some(fence) },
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
