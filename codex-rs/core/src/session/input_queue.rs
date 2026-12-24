use crate::agent::control::FollowupWake;
use crate::agent::task_coordinator::TypedFollowupAttempt;
use crate::state::ActiveTurn;
use crate::state::MailboxDeliveryPhase;
use crate::state::TurnState;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::InterAgentCommunication;
use codex_protocol::user_input::UserInput;
use serde::Serialize;
use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::io;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use tokio::sync::Mutex;
use tokio::sync::Semaphore;
use tokio::sync::watch;

use super::input_receipts::UserInputIdentity;
use super::mailbox_storage::MailboxStorage;

mod activity;
mod mailbox;
mod turn_transfer;

const MAX_PENDING_MAILBOX_COMMUNICATIONS: usize = 1_024;
const MAX_SEEN_MAILBOX_COMMUNICATION_IDS: usize = 4_096;
const MAX_PENDING_TURN_INPUT_ITEMS: usize = 1_024;
const MAX_PENDING_TURN_INPUT_BYTES: usize = 4 * 1024 * 1024;

#[derive(Clone, Debug)]
pub(crate) struct StartInputFence {
    pub(crate) turn_id: String,
    pub(crate) cancellation: tokio_util::sync::CancellationToken,
}

impl PartialEq for StartInputFence {
    fn eq(&self, other: &Self) -> bool { self.turn_id == other.turn_id }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum TurnInput {
    UserInput {
        content: Vec<UserInput>,
        identity: UserInputIdentity,
        start_fence: Option<StartInputFence>,
    },
    ResponseItem(ResponseItem),
    /// A supplied source map is owned by accepted input until its ordered
    /// history transaction commits; failed startup must not consume it.
    AdditionalContext {
        values: indexmap::IndexMap<String, codex_protocol::protocol::AdditionalContextEntry>,
        start_fence: Option<StartInputFence>,
    },
    /// Model-visible runtime context generated inside the active turn. Unlike
    /// user or extension steering, this must not wake owner-held operations or
    /// force another turn solely because it is queued.
    InternalResponseItem(ResponseItem),
    InterAgentCommunication(MailboxInput),
}

/// The envelope is immutable; recovery may revoke its authority to start a
/// turn without changing the sender's requested delivery kind.
#[derive(Clone, Debug)]
pub(crate) struct MailboxInput {
    pub(super) communication: InterAgentCommunication,
    // Envelope content never changes after admission, even when wake authority does.
    bytes: usize,
    pub(crate) typed_followup: Option<TypedFollowupAttempt>,
    may_start_turn: bool,
    awaiting_admission_ack: bool,
    followup_wake: Option<Arc<FollowupWake>>,
    recorded: Arc<AtomicBool>,
}

impl MailboxInput {
    fn new(
        communication: InterAgentCommunication,
        typed_followup: Option<TypedFollowupAttempt>,
        bytes: usize,
    ) -> Self {
        Self {
            typed_followup,
            bytes,
            may_start_turn: communication.trigger_turn,
            awaiting_admission_ack: false,
            communication,
            followup_wake: None,
            recorded: Arc::default(),
        }
    }

    fn can_start_turn(&self) -> bool {
        self.may_start_turn && !self.is_recorded()
            && self.followup_wake.as_ref().is_none_or(|wake| wake.can_start())
    }

    pub(crate) fn is_tool_followup(&self) -> bool {
        self.typed_followup.is_some()
    }

    pub(super) fn is_recorded(&self) -> bool {
        self.recorded.load(Ordering::Acquire)
    }

    pub(super) fn mark_recorded(&self) {
        self.recorded.store(true, Ordering::Release);
    }
}

impl std::ops::Deref for MailboxInput {
    type Target = InterAgentCommunication;

    fn deref(&self) -> &InterAgentCommunication {
        &self.communication
    }
}

impl PartialEq for MailboxInput {
    fn eq(&self, other: &Self) -> bool {
        self.communication == other.communication
            && self.typed_followup == other.typed_followup
            && self.may_start_turn == other.may_start_turn
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum InputQueueActivity {
    /// Lowest priority: a deferred internal result is queued for the next
    /// request. It is worth waking an owner-held wait, but it must never mask
    /// user steering that is also pending.
    InternalCompletion,
    Mailbox,
    Steer,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct PendingInputAdmissionError {
    pub(crate) max_items: usize,
    pub(crate) max_bytes: usize,
}

/// Turn-local pending input storage owned by the input queue flow.
#[derive(Default)]
pub(crate) struct TurnInputQueue {
    items: Vec<TurnInput>,
    bytes: usize,
}

/// Recovery owns the byte charge along with each batch. Uninspected batches
/// already have an exact aggregate; an inspected batch also has per-item
/// charges because history can commit a prefix before interruption.
#[derive(Default)]
pub(crate) struct InFlightTurnInput {
    // The marker belongs only to context injected by the preceding prompt.
    items: VecDeque<(TurnInput, Option<usize>, bool)>,
    bytes: usize,
}

impl InFlightTurnInput {
    pub(crate) fn inspected(items: &[TurnInput], prompt_context: &HashSet<usize>) -> Self {
        let mut bytes = 0usize;
        let items = items.iter().enumerate().map(|(index, item)| {
            let charge = turn_input_size_bytes(item);
            bytes = bytes.saturating_add(charge);
            (item.clone(), Some(charge), prompt_context.contains(&index))
        }).collect();
        Self { items, bytes }
    }

    fn retain_batch(&mut self, items: &[TurnInput], bytes: usize) {
        self.items.extend(items.iter().cloned().map(|item| (item, None, false)));
        self.bytes = self.bytes.saturating_add(bytes);
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub(crate) fn front(&self) -> Option<&TurnInput> {
        self.items.front().map(|(item, ..)| item)
    }

    pub(crate) fn acknowledge_front(&mut self) {
        if let Some((item, charge, _)) = self.items.pop_front() {
            // Only a stop before inspection can acknowledge an unpriced
            // entry; it subtracts that one item, never the uncommitted tail.
            self.bytes = self.bytes.saturating_sub(charge.unwrap_or_else(|| turn_input_size_bytes(&item)));
        }
    }

    /// Prior vetoes may have shortened the prefix. The not-yet-inspected
    /// suffix still identifies this occurrence even for identical prompts.
    pub(super) fn reject_prompt(&mut self, input: &[TurnInput], index: usize) {
        let Some(end) = self.items.len().checked_sub(input.len() - index - 1) else {
            return;
        };
        let count = if index > 0 && matches!(&input[index - 1], TurnInput::AdditionalContext { .. }) {
            2
        } else {
            1
        };
        let Some(start) = end.checked_sub(count) else { return };
        let end = end + self.items.range(end..).take_while(|entry| entry.2).count();
        for (item, charge, _) in self.items.drain(start..end) {
            self.bytes = self.bytes.saturating_sub(charge.unwrap_or_else(|| turn_input_size_bytes(&item)));
        }
    }

    fn into_queue(self) -> TurnInputQueue {
        // A retained prompt will run inspection again. Only a leading
        // injected suffix already has a committed prompt and needs replay.
        let mut leading = true;
        let mut queue = TurnInputQueue { items: Vec::new(), bytes: self.bytes };
        for (item, charge, injected) in self.items {
            leading &= injected;
            if injected && !leading {
                queue.bytes = queue.bytes.saturating_sub(charge.unwrap_or_default());
            } else {
                queue.items.push(item);
            }
        }
        queue.retain_live_starts();
        queue
    }
}

/// Session-scoped pending input storage and active-turn mailbox delivery coordination.
pub(crate) struct InputQueue {
    input_receipt_ids: std::sync::Mutex<HashSet<String>>,
    // Last in the queue lock order; never held across an await. Nested tool
    // admission shares this fence with successful steering commits.
    user_intent: std::sync::Mutex<UserIntentState>,
    activity_tx: watch::Sender<InputQueueActivity>,
    agent_activity_tx: watch::Sender<InputQueueActivity>,
    startup_recovery_items: Arc<Mutex<TurnInputQueue>>,
    mailbox: Mailbox,
    // Bound receiver-owned writes before they can wait on the mailbox owner.
    // Staging has its own ceiling: a full live queue can still recognize a
    // retry or accept an in-place replacement, without unbounded waiters.
    mailbox_staging_items: Arc<Semaphore>,
    mailbox_staging_bytes: Arc<Semaphore>,
    max_pending_mailbox_communications: usize,
    max_seen_mailbox_communication_ids: usize,
    max_pending_turn_input_items: usize,
    max_pending_turn_input_bytes: usize,
}

#[derive(Default)]
struct UserIntentState {
    // Epochs are only compared for equality, so steering admissions wrap the
    // counter instead of exhausting it; the epoch still changes on every one.
    accepted: u64,
    incorporated: u64,
}

pub(crate) struct TransferredStartupInput {
    pub(crate) has_start_work: bool,
    pub(crate) followup_wake: Option<Arc<FollowupWake>>,
    pub(crate) tool_followup_mail: Option<MailboxInput>,
    pub(crate) validation_origin: Option<(String, String)>,
}

#[derive(Default)]
struct MailboxState {
    pending_mails: VecDeque<(MailboxInput, usize)>,
    storage: Option<MailboxStorage>,
    bytes: usize,
    // true until history acknowledgment (or explicit supersession). One index
    // owns both retry deduplication and outstanding delivery, without dual hashes.
    seen_communication_ids: HashMap<codex_protocol::ResponseItemId, bool>,
    seen_communication_id_order: VecDeque<codex_protocol::ResponseItemId>,
    // Exact consumed identities only when there is no receiver rollout.
    // Durable mail uses receiver-owned history instead of retaining every ID.
    transient_consumed_ids: HashSet<codex_protocol::ResponseItemId>,
    // Retain revision watermarks after consumption, not just while mail is queued.
    progress_revisions: indexmap::IndexMap<(codex_protocol::AgentPath, codex_protocol::AgentPath, String, String), u64>,
    // Host validation scope bound to an identified follow-up at first mailbox
    // acceptance. It follows the mail through in-memory recovery and is
    // dropped at history acknowledgment.
    validation_origins: HashMap<codex_protocol::ResponseItemId, (String, String)>,
}

// Mailbox persistence can suspend. Move the state into the admitted operation
// and return it on drop, including cancellation, before admitting the next one.
struct Mailbox {
    turn: tokio::sync::Semaphore,
    state: std::sync::Mutex<MailboxState>,
}

struct MailboxLease<'a> {
    owner: &'a Mailbox,
    state: MailboxState,
    _turn: tokio::sync::SemaphorePermit<'a>,
}

impl Mailbox {
    fn lease<'a>(&'a self, turn: tokio::sync::SemaphorePermit<'a>) -> MailboxLease<'a> {
        let mut slot = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        MailboxLease { owner: self, state: std::mem::take(&mut *slot), _turn: turn }
    }

    async fn lock(&self) -> MailboxLease<'_> {
        let Ok(turn) = self.turn.acquire().await else {
            unreachable!("mailbox admission never closes");
        };
        self.lease(turn)
    }

    fn try_lock(&self) -> Result<MailboxLease<'_>, tokio::sync::TryAcquireError> {
        self.turn.try_acquire().map(|turn| self.lease(turn))
    }
}

impl std::ops::Deref for MailboxLease<'_> {
    type Target = MailboxState;

    fn deref(&self) -> &MailboxState {
        &self.state
    }
}

impl std::ops::DerefMut for MailboxLease<'_> {
    fn deref_mut(&mut self) -> &mut MailboxState {
        &mut self.state
    }
}

impl Drop for MailboxLease<'_> {
    fn drop(&mut self) {
        let mut slot = self.owner.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        *slot = std::mem::take(&mut self.state);
    }
}

impl InputQueue {
    pub(super) fn remember_input_receipt(&self, id: &str) -> bool {
        self.input_receipt_ids.lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert(id.to_string())
    }

    pub(super) fn forget_input_receipt(&self, id: &str) {
        self.input_receipt_ids.lock().unwrap_or_else(std::sync::PoisonError::into_inner).remove(id);
    }
    pub(crate) fn new() -> Self {
        let (activity_tx, _) = watch::channel(InputQueueActivity::Mailbox);
        let (agent_activity_tx, _) = watch::channel(InputQueueActivity::Mailbox);
        Self {
            input_receipt_ids: Default::default(),
            user_intent: std::sync::Mutex::new(UserIntentState::default()),
            activity_tx,
            agent_activity_tx,
            startup_recovery_items: Arc::new(Mutex::new(TurnInputQueue::default())),
            mailbox: Mailbox {
                turn: tokio::sync::Semaphore::new(1),
                state: Default::default(),
            },
            mailbox_staging_items: Arc::new(Semaphore::new(MAX_PENDING_MAILBOX_COMMUNICATIONS)),
            mailbox_staging_bytes: Arc::new(Semaphore::new(MAX_PENDING_TURN_INPUT_BYTES)),
            max_pending_mailbox_communications: MAX_PENDING_MAILBOX_COMMUNICATIONS,
            max_seen_mailbox_communication_ids: MAX_SEEN_MAILBOX_COMMUNICATION_IDS,
            max_pending_turn_input_items: MAX_PENDING_TURN_INPUT_ITEMS,
            max_pending_turn_input_bytes: MAX_PENDING_TURN_INPUT_BYTES,
        }
    }

    pub(crate) async fn turn_state_for_sub_id(
        &self,
        active_turn: &Mutex<Option<ActiveTurn>>,
        sub_id: &str,
    ) -> Option<Arc<Mutex<TurnState>>> {
        let active = active_turn.lock().await;
        active.as_ref().and_then(|active_turn| {
            active_turn
                .task
                .as_ref()
                .is_some_and(|task| task.turn_context.sub_id == sub_id)
                .then(|| Arc::clone(&active_turn.turn_state))
        })
    }

    /// Cancellation also owns detached turns. Never use this for input admission.
    pub(super) async fn stop_steering(
        &self,
        active_turn: &Mutex<Option<ActiveTurn>>,
        sub_id: &str,
    ) -> Option<Arc<Mutex<TurnState>>> {
        let active = active_turn.lock().await;
        let owner = active.as_ref().map(|active_turn| {
            let matches = active_turn.task.as_ref().is_some_and(|task| task.turn_context.sub_id == sub_id)
                || active_turn.terminal.as_ref().is_some_and(|terminal| terminal.turn_id() == sub_id);
            if matches {
                active_turn.steering_stop.cancel();
            }
            (Arc::clone(&active_turn.turn_state), matches)
        });
        // A completed owner may already have transferred its queue. Follow
        // the recovery -> state lock order and fence only that turn's inputs.
        let recovered = self.startup_recovery_items.lock().await;
        let state = match &owner {
            Some((state, _)) => Some(state.lock().await),
            None => None,
        };
        for item in recovered.items.iter().chain(state.iter().flat_map(|state| {
            state.input_in_flight.items.iter().map(|(item, ..)| item).chain(&state.pending_input.items)
        })) {
            if let TurnInput::UserInput { identity, start_fence: Some(fence), .. } = item
                && fence.turn_id == sub_id
                && identity.accepted_receipt().is_none_or(|receipt| receipt.is_steer())
            {
                fence.cancellation.cancel();
            }
        }
        drop(state);
        owner.and_then(|(state, matches)| matches.then_some(state))
    }

    pub(super) async fn revoke_steers(
        &self,
        turn_state: &Mutex<TurnState>,
    ) -> Vec<Arc<super::input_receipts::AcceptedInputReceipt>> {
        let state = turn_state.lock().await;
        state.input_in_flight.items.iter().map(|(item, ..)| item)
            .chain(&state.pending_input.items)
            .filter_map(|item| match item {
                TurnInput::UserInput { identity: UserInputIdentity::Receipted(receipt), start_fence, .. }
                    if receipt.is_steer() => {
                        if let Some(fence) = start_fence { fence.cancellation.cancel(); }
                        Some(Arc::clone(receipt))
                    }
                _ => None,
            })
            .collect()
    }

    /// Stop cancelled turn work without discarding independently accepted mail.
    #[expect(
        clippy::await_holding_invalid_type,
        reason = "Recover mail under the existing recovery -> turn-state ownership order"
    )]
    pub(crate) async fn clear_pending_for_turn_state(&self, turn_state: &Mutex<TurnState>) {
        let mut recovered = self.startup_recovery_items.lock().await;
        let mut turn_state = turn_state.lock().await;
        turn_state.clear_pending_waiters();
        let in_flight = std::mem::take(&mut turn_state.input_in_flight);
        let pending = std::mem::take(&mut turn_state.pending_input);
        let mail = in_flight.items.into_iter().map(|(item, ..)| item).chain(pending.items).filter_map(|item| {
            let TurnInput::InterAgentCommunication(mut mail) = item else { return None };
            if mail.is_recorded() { return None; }
            mail.may_start_turn = false;
            Some(TurnInput::InterAgentCommunication(mail))
        });
        // Each transfer drained a prefix. Recover it before the queue suffix;
        // do not signal an autonomous wake for any work from the cancelled turn.
        let mut retained = TurnInputQueue::from_items(mail.collect());
        retained.append(&mut recovered);
        *recovered = retained;
    }

    pub(crate) async fn defer_mailbox_delivery_to_next_turn(
        &self,
        active_turn: &Mutex<Option<ActiveTurn>>,
        sub_id: &str,
    ) {
        let turn_state = self.turn_state_for_sub_id(active_turn, sub_id).await;
        let Some(turn_state) = turn_state else {
            return;
        };
        let mut turn_state = turn_state.lock().await;
        if turn_state
            .pending_input
            .items
            .iter()
            .any(TurnInput::requires_turn_continuation)
        {
            return;
        }
        turn_state.set_mailbox_delivery_phase(MailboxDeliveryPhase::NextTurn);
    }

    pub(crate) async fn accept_mailbox_delivery_for_current_turn(
        &self,
        active_turn: &Mutex<Option<ActiveTurn>>,
        sub_id: &str,
    ) {
        let turn_state = self.turn_state_for_sub_id(active_turn, sub_id).await;
        let Some(turn_state) = turn_state else {
            return;
        };
        self.accept_mailbox_delivery_for_turn_state(turn_state.as_ref())
            .await;
    }

    pub(super) async fn accept_mailbox_delivery_for_turn_state(
        &self,
        turn_state: &Mutex<TurnState>,
    ) {
        turn_state
            .lock()
            .await
            .accept_mailbox_delivery_for_current_turn();
    }

    // Both queue locks must remain held through admission so recovery and active input are
    // measured as one atomic bounded queue.
    #[allow(clippy::await_holding_invalid_type, clippy::await_holding_lock)]
    pub(super) async fn extend_pending_input_and_accept_mailbox_delivery_for_turn_state(
        &self,
        turn_state: &Mutex<TurnState>,
        input: &[TurnInput],
        persist: impl AsyncFnOnce() -> Result<bool, super::SteerInputError>,
        commit_context: impl FnOnce(),
    ) -> Result<(), super::SteerInputError> {
        let bytes = turn_input_batch_bytes(input);
        {
            let recovered = self.startup_recovery_items.lock().await;
            let mut turn_state = turn_state.lock().await;
            self.check_pending_turn_input_capacity(
                &recovered,
                &turn_state.pending_input,
                input.len(),
                bytes,
            ).map_err(|error| super::SteerInputError::PendingInputLimitExceeded {
                max_items: error.max_items, max_bytes: error.max_bytes,
            })?;
            // Capacity and receipt publication share the queue's existing locks.
            // No observer cancellation can split the FULL commit from insertion:
            // the session tracker owns this admission future.
            if !persist().await? { return Ok(()); }
            // All fallible admission checks are complete. The caller already
            // holds its context guards; commit them without another await before
            // publishing input or waking its consumers.
            let mut intent = self
                .user_intent
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            commit_context();
            turn_state.pending_input.items.extend_from_slice(input);
            turn_state.pending_input.bytes += bytes;
            turn_state.accept_mailbox_delivery_for_current_turn();
            if input.iter().any(TurnInput::is_steering_input) {
                intent.accepted = intent.accepted.wrapping_add(1);
            }
        }
        self.activity_tx.send_replace(InputQueueActivity::Steer);
        self.agent_activity_tx
            .send_replace(InputQueueActivity::Steer);
        Ok(())
    }

    // Keep the same lock ordering and atomic capacity check as the accepting path above.
    #[allow(clippy::await_holding_invalid_type, clippy::await_holding_lock)]
    pub(crate) async fn extend_pending_input_for_turn_state(
        &self,
        turn_state: &Mutex<TurnState>,
        input: &mut Vec<TurnInput>,
    ) -> Result<(), PendingInputAdmissionError> {
        let bytes = turn_input_batch_bytes(input);
        let recovered = self.startup_recovery_items.lock().await;
        let mut turn_state = turn_state.lock().await;
        self.check_pending_turn_input_capacity(
            &recovered,
            &turn_state.pending_input,
            input.len(),
            bytes,
        )?;
        let mut intent = self
            .user_intent
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let steering = input.iter().any(TurnInput::is_steering_input);
        turn_state.pending_input.items.append(input);
        turn_state.pending_input.bytes += bytes;
        if steering {
            intent.accepted = intent.accepted.wrapping_add(1);
        }
        Ok(())
    }

    /// Admits model-visible input into an active turn and wakes consumers that
    /// suspend until steering activity arrives.
    pub(crate) async fn extend_pending_input_for_active_turn_state(
        &self,
        turn_state: &Mutex<TurnState>,
        input: &mut Vec<TurnInput>,
    ) -> Result<(), PendingInputAdmissionError> {
        let had_input = !input.is_empty();
        self.extend_pending_input_for_turn_state(turn_state, input)
            .await?;
        if had_input {
            self.activity_tx.send_replace(InputQueueActivity::Steer);
            self.agent_activity_tx
                .send_replace(InputQueueActivity::Steer);
        }
        Ok(())
    }

    /// Apply the same per-batch bound when a public injection records
    /// directly into idle history instead of entering the active queue.
    pub(crate) fn check_response_item_batch(
        &self,
        items: &[ResponseItem],
    ) -> Result<(), PendingInputAdmissionError> {
        self.check_turn_input_capacity(items.len(), || {
            items
                .iter()
                .map(serialized_size)
                .fold(0usize, usize::saturating_add)
        })
    }

    fn check_pending_turn_input_capacity(
        &self,
        recovered: &TurnInputQueue,
        active: &TurnInputQueue,
        incoming_items: usize,
        incoming_bytes: usize,
    ) -> Result<(), PendingInputAdmissionError> {
        let item_count = recovered
            .items
            .len()
            .saturating_add(active.items.len())
            .saturating_add(incoming_items);
        self.check_turn_input_capacity(item_count, || {
            recovered
                .bytes
                .saturating_add(active.bytes)
                .saturating_add(incoming_bytes)
        })
    }

    // Check the item limit before sizing a potentially oversized public injection.
    fn check_turn_input_capacity(
        &self,
        item_count: usize,
        byte_count: impl FnOnce() -> usize,
    ) -> Result<(), PendingInputAdmissionError> {
        if item_count > self.max_pending_turn_input_items
            || byte_count() > self.max_pending_turn_input_bytes
        {
            return Err(PendingInputAdmissionError {
                max_items: self.max_pending_turn_input_items,
                max_bytes: self.max_pending_turn_input_bytes,
            });
        }
        Ok(())
    }
}

fn turn_input_batch_bytes(items: &[TurnInput]) -> usize {
    items
        .iter()
        .map(turn_input_size_bytes)
        .fold(0usize, usize::saturating_add)
}

fn turn_input_size_bytes(input: &TurnInput) -> usize {
    match input {
        TurnInput::UserInput { content, identity, .. } => {
            serialized_size(&(content, identity.client_id()))
        }
        TurnInput::ResponseItem(item) | TurnInput::InternalResponseItem(item) => {
            serialized_size(item)
        }
        TurnInput::InterAgentCommunication(mail) => mail.bytes,
        TurnInput::AdditionalContext { values, .. } => serialized_size(values),
    }
}

fn serialized_size(value: &impl Serialize) -> usize {
    let mut counter = ByteCounter::default();
    serde_json::to_writer(&mut counter, value).map_or(usize::MAX, |()| counter.bytes)
}

#[derive(Default)]
struct ByteCounter {
    bytes: usize,
}

impl io::Write for ByteCounter {
    // This writer always consumes the full slice. Avoid the default
    // short-write retry loop for every JSON field and escaped content chunk.
    #[inline(always)]
    fn write_all(&mut self, buffer: &[u8]) -> io::Result<()> {
        self.bytes = self.bytes.saturating_add(buffer.len());
        Ok(())
    }

    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        self.bytes = self.bytes.saturating_add(buffer.len());
        Ok(buffer.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl TurnInputQueue {
    fn from_items(mut items: Vec<TurnInput>) -> Self {
        items.retain(TurnInput::is_unsettled);
        let bytes = turn_input_batch_bytes(&items);
        Self { items, bytes }
    }

    fn append(&mut self, other: &mut Self) {
        self.bytes = self.bytes.saturating_add(std::mem::take(&mut other.bytes));
        self.items.append(&mut other.items);
    }

    fn take_non_mail(&mut self) -> Self {
        if !self.items.iter().any(|item| matches!(item, TurnInput::InterAgentCommunication(_))) {
            return std::mem::take(self);
        }
        let mut retained_bytes = 0usize;
        let items: Vec<_> = self.items.extract_if(.., |item| match item {
            TurnInput::InterAgentCommunication(mail) => {
                retained_bytes = retained_bytes.saturating_add(mail.bytes);
                false
            }
            _ => true,
        }).collect();
        let bytes = self.bytes.saturating_sub(retained_bytes);
        self.bytes = retained_bytes;
        Self { items, bytes }
    }

    fn retain_live_starts(&mut self) {
        self.retain_items(TurnInput::is_unsettled);
    }

    fn retain_items(&mut self, mut predicate: impl FnMut(&TurnInput) -> bool) {
        self.items.retain(|item| {
            let live = predicate(item);
            if !live {
                self.bytes = self.bytes.saturating_sub(turn_input_size_bytes(item));
            }
            live
        });
    }

    fn iter(&self) -> impl Iterator<Item = &TurnInput> {
        self.items.iter().filter(|item| item.is_unsettled())
    }



    fn has_steering_input(&self) -> bool {
        self.iter().any(TurnInput::is_steering_input)
    }
}

impl TurnInput {
    pub(crate) fn start_fence(&self) -> Option<&StartInputFence> {
        match self {
            Self::UserInput { start_fence, .. } | Self::AdditionalContext { start_fence, .. } => start_fence.as_ref(),
            _ => None,
        }
    }

    pub(crate) fn is_cancelled_start(&self) -> bool {
        self.start_fence().is_some_and(|fence| fence.cancellation.is_cancelled())
    }
    fn is_unsettled(&self) -> bool {
        !self.is_cancelled_start()
            && !matches!(self, Self::InterAgentCommunication(mail) if mail.is_recorded())
    }

    fn is_steering_input(&self) -> bool {
        if self.is_cancelled_start() { return false; }
        matches!(
            self,
            Self::UserInput { .. } | Self::ResponseItem(_) | Self::AdditionalContext { .. }
        )
    }

    fn requires_turn_continuation(&self) -> bool {
        if self.is_cancelled_start() { return false; }
        match self {
            Self::InternalResponseItem(_) => false,
            Self::InterAgentCommunication(mail) => mail.can_start_turn(),
            Self::UserInput { .. } | Self::ResponseItem(_) | Self::AdditionalContext { .. } => true,
        }
    }
}

