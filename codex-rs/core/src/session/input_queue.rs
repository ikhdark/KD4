use crate::agent::control::FollowupWake;
use crate::agent::control::MailboxTaskMessage;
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
use super::mailbox_storage::MailboxSaveOutcome;
use super::mailbox_storage::MailboxStorage;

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
    items: VecDeque<(TurnInput, Option<usize>)>,
    bytes: usize,
}

impl InFlightTurnInput {
    pub(crate) fn inspected(items: &[TurnInput]) -> Self {
        let mut bytes = 0usize;
        let items = items.iter().map(|item| {
            let charge = turn_input_size_bytes(item);
            bytes = bytes.saturating_add(charge);
            (item.clone(), Some(charge))
        }).collect();
        Self { items, bytes }
    }

    fn retain_batch(&mut self, items: &[TurnInput], bytes: usize) {
        self.items.extend(items.iter().cloned().map(|item| (item, None)));
        self.bytes = self.bytes.saturating_add(bytes);
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub(crate) fn front(&self) -> Option<&TurnInput> {
        self.items.front().map(|(item, _)| item)
    }

    pub(crate) fn acknowledge_front(&mut self) {
        if let Some((item, charge)) = self.items.pop_front() {
            // Only a stop before inspection can acknowledge an unpriced
            // entry; it subtracts that one item, never the uncommitted tail.
            self.bytes = self.bytes.saturating_sub(charge.unwrap_or_else(|| turn_input_size_bytes(&item)));
        }
    }

    fn into_queue(self) -> TurnInputQueue {
        let mut queue = TurnInputQueue {
            items: self.items.into_iter().map(|(item, _)| item).collect(),
            bytes: self.bytes,
        };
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

    pub(crate) fn incorporated_user_intent_epoch(&self) -> u64 {
        self.user_intent
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .incorporated
    }

    pub(super) fn is_current_user_intent(&self, authoring_epoch: u64) -> bool {
        self.user_intent
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .accepted
            == authoring_epoch
    }

    /// Both steering admission paths hold this queue lock through the epoch
    /// advance, including durable receipt reservation. Keep it until the
    /// reconciled answer commits, so input cannot slip between check and append.
    pub(crate) async fn lock_reconciled_final_publication(
        &self,
        authoring_epoch: u64,
    ) -> Option<tokio::sync::OwnedMutexGuard<TurnInputQueue>> {
        let guard = Arc::clone(&self.startup_recovery_items).lock_owned().await;
        self.is_current_user_intent(authoring_epoch).then_some(guard)
    }

    /// True once a steer has committed to input custody but has not been drained.
    pub(super) fn has_pending_user_intent(&self) -> bool {
        let intent = self
            .user_intent
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        intent.accepted != intent.incorporated
    }

    /// Wait for successfully admitted steering newer than a request's input.
    /// Subscribe before checking the retained epoch so an arrival cannot be
    /// lost, even when a later mailbox wake overwrites the watch's value.
    pub(crate) async fn wait_for_user_intent_change(&self, authoring_epoch: u64) {
        let mut activity_rx = self.activity_tx.subscribe();
        loop {
            let accepted = self
                .user_intent
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .accepted;
            if accepted != authoring_epoch {
                return;
            }
            if activity_rx.changed().await.is_err() {
                std::future::pending::<()>().await;
            }
        }
    }

    /// Poll the first dispatch under the steering commit fence. Once admitted,
    /// the same owner future must settle even if later steering changes intent.
    pub(crate) fn admit_code_mode_tool<T>(
        &self,
        authoring_epoch: u64,
        admit: impl FnOnce() -> T,
    ) -> Result<T, u64> {
        let intent = self
            .user_intent
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if intent.accepted != authoring_epoch {
            return Err(intent.accepted);
        }
        Ok(admit())
    }



    /// Subscribes to activity wakes, then reports what is already pending.
    ///
    /// Subscribing first is what makes the pair safe: anything that lands
    /// between the two is retained state the caller sees on the second half, or
    /// a wake the receiver has already registered for.
    pub(crate) async fn subscribe_code_mode_activity(
        &self,
        turn_state: Option<&Mutex<TurnState>>,
        has_internal_completion: bool,
    ) -> (
        watch::Receiver<InputQueueActivity>,
        Option<InputQueueActivity>,
    ) {
        let activity_rx = self.activity_tx.subscribe();
        let pending_activity = self
            .pending_activity(turn_state, has_internal_completion)
            .await;
        (activity_rx, pending_activity)
    }

    /// Agent waits retain their original policy: any mailbox message wakes them.
    pub(crate) async fn subscribe_agent_activity(
        &self,
        turn_state: Option<&Mutex<TurnState>>,
    ) -> (
        watch::Receiver<InputQueueActivity>,
        Option<InputQueueActivity>,
    ) {
        let receiver = self.agent_activity_tx.subscribe();
        let pending = self.pending_agent_activity(turn_state).await;
        (receiver, pending)
    }

    pub(crate) async fn pending_agent_activity(
        &self,
        turn_state: Option<&Mutex<TurnState>>,
    ) -> Option<InputQueueActivity> {
        let mut pending = self.pending_activity(turn_state, false).await;
        if pending != Some(InputQueueActivity::Steer) && self.has_pending_mailbox_items().await {
            pending = Some(InputQueueActivity::Mailbox);
        }
        pending
    }

    /// A watch is a wake hint, never a retained activity or its priority.
    pub(crate) async fn next_agent_activity(
        &self,
        turn_state: Option<&Mutex<TurnState>>,
        receiver: &mut watch::Receiver<InputQueueActivity>,
    ) -> InputQueueActivity {
        loop {
            receiver.borrow_and_update();
            if let Some(activity) = self.pending_agent_activity(turn_state).await {
                return activity;
            }
            if receiver.changed().await.is_err() {
                std::future::pending::<()>().await;
            }
        }
    }

    /// Derives the highest-priority pending activity from queue state.
    ///
    /// The watch channel carries only its latest value, so a low-priority wake
    /// published after steering would otherwise hide it. Every waiter
    /// re-derives from state after each wake instead of trusting that value.
    pub(crate) async fn pending_activity(
        &self,
        turn_state: Option<&Mutex<TurnState>>,
        has_internal_completion: bool,
    ) -> Option<InputQueueActivity> {
        let has_recovered_steer = self
            .startup_recovery_items
            .lock()
            .await
            .iter()
            .any(TurnInput::is_steering_input);
        let has_pending_steer = if let Some(turn_state) = turn_state {
            turn_state.lock().await.pending_input.has_steering_input()
        } else {
            false
        };
        if has_recovered_steer || has_pending_steer {
            Some(InputQueueActivity::Steer)
        } else if self.has_trigger_turn_mailbox_items().await {
            Some(InputQueueActivity::Mailbox)
        } else if has_internal_completion {
            Some(InputQueueActivity::InternalCompletion)
        } else {
            None
        }
    }


    pub(crate) async fn enqueue_mailbox_communication(
        self: &Arc<Self>,
        communication: InterAgentCommunication,
        task_message: Option<MailboxTaskMessage>,
    ) -> Result<bool, codex_protocol::error::CodexErr> {
        self.enqueue_mailbox_communication_with_origin(
            communication,
            /*validation_origin*/ None,
            task_message,
        )
        .await
    }

    pub(super) async fn enqueue_mailbox_communication_with_origin(
        self: &Arc<Self>,
        mut communication: InterAgentCommunication,
        validation_origin: Option<(String, String)>,
        mut task_message: Option<MailboxTaskMessage>,
    ) -> Result<bool, codex_protocol::error::CodexErr> {
        if let Some(progress) = &communication.progress
            && (communication.trigger_turn || communication.id.is_none()
                || progress.task_id.trim_start().is_empty() || progress.attempt_id.trim_start().is_empty()
                || progress.task_id.len() > 256 || progress.attempt_id.len() > 256
                || progress.revision > (1_u64 << 53) - 1)
        {
            return Err(codex_protocol::error::CodexErr::InvalidRequest(
                "progress requires an identified, queue-only snapshot with nonempty task_id/attempt_id (at most 256 bytes) and an exact JavaScript integer revision".into(),
            ));
        }
        let staging_full = || codex_protocol::error::CodexErr::InvalidRequest(
            "session mailbox admission backlog is full; retry after pending admissions finish".into(),
        );
        let item_permit = Arc::clone(&self.mailbox_staging_items)
            .try_acquire_owned()
            .map_err(|_| staging_full())?;
        let bytes = serialized_size(&communication);
        let staged_bytes = if bytes > self.max_pending_turn_input_bytes {
            // Oversized mail can still acknowledge an already seen ID or a
            // superseded progress revision. None of those paths reads the
            // body or applies admission effects, so do not stage that body.
            communication.content = String::new();
            communication.encrypted_content = None;
            communication.internal_chat_message_metadata_passthrough = None;
            communication.other_recipients = Vec::new();
            task_message = None;
            serialized_size(&communication)
        } else {
            bytes
        };
        if staged_bytes > self.max_pending_turn_input_bytes {
            return Err(self.mailbox_full_error());
        }
        let byte_permit = Arc::clone(&self.mailbox_staging_bytes)
            .try_acquire_many_owned(u32::try_from(staged_bytes).map_err(|_| staging_full())?)
            .map_err(|_| staging_full())?;
        // Parked and live sends both retain admission custody if the observer
        // leaves between durable publication and in-memory insertion.
        let queue = Arc::clone(self);
        tokio::spawn(async move {
            let (_item_permit, _byte_permit) = (item_permit, byte_permit);
            queue
                .admit_mailbox_communication(communication, bytes, validation_origin, task_message)
                .await
        })
        .await
        .map_err(io::Error::other)?
    }

    fn mailbox_full_error(&self) -> codex_protocol::error::CodexErr {
        codex_protocol::error::CodexErr::InvalidRequest(format!(
            "session mailbox is full ({} messages or {} bytes); retry after messages are consumed",
            self.max_pending_mailbox_communications, self.max_pending_turn_input_bytes
        ))
    }

    async fn admit_mailbox_communication(
        &self,
        mut communication: InterAgentCommunication,
        mut bytes: usize,
        validation_origin: Option<(String, String)>,
        task_message: Option<MailboxTaskMessage>,
    ) -> Result<bool, codex_protocol::error::CodexErr> {
        let typed_followup = task_message.as_ref()
            .and_then(MailboxTaskMessage::typed_followup_attempt);
        // Qualify before taking the mailbox lock. A known stale fresh send
        // cannot publish preview or scheduling effects; a retry still belongs
        // to the envelope that originally acquired the identity.
        let qualification = match task_message.as_ref() {
            Some(message) if typed_followup.is_some() => Some(
                message.lock_typed_followup_receiver(&communication.recipient).await,
            ),
            _ => None,
        };
        let mut mailbox = self.mailbox.lock().await;
        if mailbox.storage.is_some() && communication.id.is_none() {
            let id = codex_protocol::ResponseItemId::new("mail");
            // Count the newly serialized optional field without serializing
            // the unchanged payload again under the mailbox owner.
            bytes = bytes.saturating_add(b",\"id\":".len() + serialized_size(&id));
            communication.id = Some(id);
        }
        let duplicate = if let Some(id) = communication.id.as_ref() {
            if mailbox.seen_communication_ids.contains_key(id)
                || mailbox.transient_consumed_ids.contains(id)
            {
                true
            } else if let Some(storage) = mailbox.storage.as_ref() {
                storage.reclamation_is_deferred(id) || storage.has_terminal_identity(id).await?
            } else {
                false
            }
        } else {
            false
        };
        if duplicate {
            if let Some(storage) = &mut mailbox.storage {
                storage.confirm_current().await?;
            }
            if let Some((mail, _)) = mailbox.pending_mails.iter_mut().find(|(mail, _)| {
                mail.awaiting_admission_ack && mail.id == communication.id
            }) {
                // Complete the original admission, not the retry's payload,
                // preview, provenance or follow-up wake.
                mail.awaiting_admission_ack = false;
                mail.may_start_turn = mail.communication.trigger_turn;
                let can_start_turn = mail.can_start_turn();
                drop(mailbox);
                self.notify_mailbox_admission(can_start_turn);
                return Ok(true);
            }
            return Ok(false);
        }
        let _active_typed_followup = match qualification {
            Some(result) => Some(result.map_err(io::Error::other)?.ok_or_else(|| {
                codex_protocol::error::CodexErr::InvalidRequest(
                    "follow-up's admitted typed attempt is no longer active; recover the current task before sending a correction".into(),
                )
            })?),
            None => None,
        };
        let progress_query = communication.progress.as_ref().map(|progress| ProgressQuery {
            author: &communication.author, recipient: &communication.recipient,
            task: &progress.task_id, attempt: &progress.attempt_id,
        });
        // Watermarks are never removed: a borrowed lookup yields an index that
        // remains valid through admission, avoiding per-snapshot key allocation
        // and repeated hashing of the same author/task/attempt identity.
        let progress_index = progress_query.as_ref().and_then(|key| mailbox.progress_revisions.get_index_of(key));
        if progress_query.is_some() && progress_index.is_none()
            && mailbox.progress_revisions.len() >= self.max_seen_mailbox_communication_ids
        {
            return Err(codex_protocol::error::CodexErr::InvalidRequest(
                "mailbox progress identity capacity reached; no existing revision watermark was discarded; send nonreplaceable information without progress metadata".into(),
            ));
        }
        if let Some(index) = progress_index
            && mailbox.progress_revisions.get_index(index).is_some_and(|(_, revision)|
                communication.progress.as_ref().is_some_and(|progress| progress.revision <= *revision))
        {
            // Admission acknowledgement also covers a snapshot already superseded.
            if let Some(storage) = &mut mailbox.storage {
                storage.confirm_current().await?;
            }
            return Ok(false);
        }
        // A nonreplaceable message is an ordering barrier. Never move a snapshot
        // across a result/error/blocker/control transition, even from another sender.
        let replace = progress_query.as_ref().and_then(|key| mailbox.pending_mails.iter()
            .enumerate().rev()
            .take_while(|(_, (mail, _))| mail.progress.is_some())
            .find(|(_, (mail, _))| progress_key_matches(mail, key))
            .map(|(index, _)| index));
        let removed_bytes = replace.map_or(0, |index| mailbox.pending_mails[index].1);
        if (replace.is_none() && mailbox.pending_mails.len() >= self.max_pending_mailbox_communications)
            || mailbox.bytes.saturating_sub(removed_bytes).saturating_add(bytes) > self.max_pending_turn_input_bytes
        {
            return Err(self.mailbox_full_error());
        }
        let replaced_id = replace.and_then(|index| mailbox.pending_mails[index].0.id.clone());
        let mut parent_sync_error = None;
        if let Some(storage) = &mut mailbox.storage {
            let mut next = storage.snapshot_for_update();
            if let Some(id) = &replaced_id {
                next.pending.retain(|mail| mail.id.as_ref() != Some(id));
                next.superseded.push_back(id.clone());
                if next.superseded.len() > self.max_seen_mailbox_communication_ids {
                    next.superseded.pop_front();
                }
            }
            if let (Some(attempt), Some(id)) = (typed_followup, &communication.id) {
                next.typed_followups.insert(id.clone(), attempt);
            }
            next.pending.push(communication.clone());
            if let MailboxSaveOutcome::InstalledWithoutParentSync(error) =
                storage.save(next).await?
            {
                parent_sync_error = Some(error);
            }
        }
        if let Some(index) = replace {
            if mailbox.pending_mails.remove(index).is_some()
                && let Some(id) = replaced_id
                && let Some(outstanding) = mailbox.seen_communication_ids.get_mut(&id)
            {
                *outstanding = false;
            }
            mailbox.bytes -= removed_bytes;
        }
        if let Some(progress) = &communication.progress {
            if let Some(index) = progress_index {
                if let Some((_, revision)) = mailbox.progress_revisions.get_index_mut(index) { *revision = progress.revision; }
            } else if let Some(key) = progress_key(&communication) {
                mailbox.progress_revisions.insert(key, progress.revision);
            }
        }
        if let Some(id) = communication.id.as_ref() {
            mailbox.seen_communication_ids.insert(id.clone(), true);
            mailbox.seen_communication_id_order.push_back(id.clone());
            // Deduplication and all rejection checks happened before either
            // mail or its provenance could become visible.
            if communication.trigger_turn
                && let Some(scope) = validation_origin
                && mailbox.validation_origins.len() < self.max_seen_mailbox_communication_ids
            {
                mailbox
                    .validation_origins
                    .entry(id.clone())
                    .or_insert(scope);
            }
            compact_seen_mailbox_ids(&mut mailbox, self.max_seen_mailbox_communication_ids);
        }
        let mut mail = MailboxInput::new(communication, typed_followup, bytes);
        // Commit preview and retain the exact wake lease at fresh admission,
        // before publishing the mail or acknowledging it. Duplicates and
        // superseded progress never reach this commit.
        mail.followup_wake = task_message.and_then(MailboxTaskMessage::accept);
        if parent_sync_error.is_some() {
            // The file already owns this envelope and supersession; mirror it
            // once, but do not grant a scheduling permit or a durable ACK.
            mail.awaiting_admission_ack = true;
            mail.may_start_turn = false;
        }
        let can_start_turn = mail.can_start_turn();
        mailbox.bytes += bytes;
        mailbox.pending_mails.push_back((mail, bytes));
        drop(mailbox);
        if let Some(error) = parent_sync_error {
            return Err(error.into());
        }
        self.notify_mailbox_admission(can_start_turn);
        Ok(true)
    }

    fn notify_mailbox_admission(&self, can_start_turn: bool) {
        self.agent_activity_tx
            .send_replace(InputQueueActivity::Mailbox);
        if can_start_turn {
            self.activity_tx.send_replace(InputQueueActivity::Mailbox);
        }
    }


    /// Startup owns the live receiver lease. A previously parked queue might
    /// already contain this snapshot, or another process might have advanced it
    /// while the receiver was detached. Only the latter replaces in-memory mail.
    pub(super) async fn attach_mailbox_storage(
        &self,
        home: std::path::PathBuf,
        session: &super::Session,
        owner: &Arc<super::session::SessionStorageOwnership>,
        rollout: &codex_thread_store::LiveThread,
        needs_materialization: bool,
        rollout_path: &std::path::Path,
    ) -> io::Result<()> {
        // Own the same recovery reservation as final publication until both
        // the durable generation and the recovered input queue are reconciled.
        let mut recovered = Arc::clone(&self.startup_recovery_items).lock_owned().await;
        let mut mailbox = self.mailbox.lock().await;
        let id = session.thread_id;
        let mut storage = MailboxStorage::load(
            home, id, owner, session.state_db(), rollout, rollout_path, needs_materialization,
        ).await?;
        let same_generation = mailbox.storage.as_ref().is_some_and(|old| old.same_generation(&storage));
        let super::mailbox_storage::MailboxRolloutFacts { mut recorded, typed_turns } =
            storage.recorded_ids(rollout).await?;
        // Migrate legacy tombstones only after the receiver's rollout owns
        // the terminal identities. Interrupted migration leaves the snapshot as fallback.
        let mut legacy: Vec<_> = storage.snapshot.stale_followups.iter()
            .filter(|id| !recorded.contains(*id)).cloned().collect();
        legacy.sort();
        storage.record_stale_followups(rollout, &legacy).await?;
        recorded.extend(storage.snapshot.stale_followups.iter().cloned());
        let was_recorded = |mail: &InterAgentCommunication| {
            mail.id.as_ref().is_some_and(|id| recorded.contains(id))
        };
        let mut next = storage.snapshot.clone();
        next.pending.retain(|mail| !was_recorded(mail));
        next.typed_followups.retain(|id, _| !recorded.contains(id));
        let migrated_tombstones = next.stale_followups.len();
        next.stale_followups.clear();
        if next.pending.len() != storage.snapshot.pending.len() || migrated_tombstones != 0 {
            // A previous process may have died before its barrier. Make the
            // observed receiver record durable before reclaiming the envelope.
            rollout.flush_durable().await.map_err(io::Error::other)?;
            // Restore the cutoff between the durable rollout commit and the
            // task-store update without delivering the accepted envelope again.
            for (message_id, turn) in typed_turns {
                if let (Some(turn), Some(attempt)) = (turn, storage.snapshot.typed_followups.get(&message_id)) {
                    let store = session.services.agent_control.task_coordinator().store()
                        .ok_or_else(|| io::Error::other("task store unavailable for recorded typed follow-up"))?;
                    store.confirm_followup_consumption(&id.to_string(), attempt.assignment_id,
                                                       attempt.attempt_id, message_id.as_str(), &turn)
                        .await.map_err(io::Error::other)?;
                }
            }
            if let MailboxSaveOutcome::InstalledWithoutParentSync(error) =
                storage.save(next).await?
            {
                // The receiver record is already durable. Keep the installed
                // generation and continue suppressing its recorded envelopes.
                tracing::warn!(%error, "mailbox reconciliation installed without confirmed parent sync");
            }
            if migrated_tombstones != 0 {
                tracing::debug!(%id, migrated_tombstones, remaining_snapshot_tombstones = 0,
                    "reclaimed legacy stale follow-up tombstones after receiver rollout barrier");
            }
        }

        if !same_generation {
            // Never discard non-mail input recovered by the existing warm path.
            *recovered = recovered.take_non_mail();
            *mailbox = MailboxState::default();
            for id in &storage.snapshot.superseded {
                mailbox.seen_communication_ids.insert(id.clone(), false);
                mailbox.seen_communication_id_order.push_back(id.clone());
            }
            for communication in &storage.snapshot.pending {
                let Some(id) = communication.id.as_ref() else {
                    unreachable!("snapshot envelope has an id");
                };
                mailbox.seen_communication_ids.insert(id.clone(), true);
                mailbox.seen_communication_id_order.push_back(id.clone());
                seed_mailbox_progress(&mut mailbox, communication);
                let bytes = serialized_size(communication);
                let mut mail = MailboxInput::new(
                    communication.clone(), storage.snapshot.typed_followups.get(id).copied(), bytes,
                );
                // A persisted envelope is not a persisted scheduling permit.
                // Only a new eligible turn may drain interrupted work.
                mail.may_start_turn = false;
                mailbox.pending_mails.push_back((mail, bytes));
                mailbox.bytes += bytes;
            }
            compact_seen_mailbox_ids(&mut mailbox, self.max_seen_mailbox_communication_ids);
        } else {
            mailbox.pending_mails.retain(|(mail, _)| !was_recorded(mail));
            mailbox.bytes = mailbox.pending_mails.iter().map(|(_, bytes)| *bytes).sum();
            recovered.retain_items(|item| {
                !matches!(item, TurnInput::InterAgentCommunication(mail) if was_recorded(mail))
            });
            recovered.retain_live_starts();
            for id in &recorded {
                if let Some(outstanding) = mailbox.seen_communication_ids.get_mut(id) {
                    *outstanding = false;
                }
                mailbox.validation_origins.remove(id);
            }
        }
        mailbox.storage = Some(storage);
        Ok(())
    }

    pub(crate) async fn seed_seen_mailbox_communication_ids_from_ids(
        &self,
        ids: impl IntoIterator<Item = codex_protocol::ResponseItemId>,
    ) {
        let mut mailbox = self.mailbox.lock().await;
        for id in ids {
            // A retained queue can still own delivery; seeding only supplies
            // missing identities and must not release their dedup fence.
            if let std::collections::hash_map::Entry::Vacant(entry) =
                mailbox.seen_communication_ids.entry(id.clone())
            {
                entry.insert(false);
                mailbox.seen_communication_id_order.push_back(id);
                compact_seen_mailbox_ids(&mut mailbox, self.max_seen_mailbox_communication_ids);
            }
        }
    }

    pub(super) async fn seed_mailbox_progress(&self, communications: Vec<InterAgentCommunication>) {
        let mut mailbox = self.mailbox.lock().await;
        for communication in communications {
            seed_mailbox_progress(&mut mailbox, &communication);
        }
    }

    /// Dispose of stale acknowledged mail without writing its message to
    /// conversation history. Keep the retry fence across process recovery.
    pub(super) async fn discard_stale_followup(
        &self,
        rollout: &codex_thread_store::LiveThread,
        mail: &MailboxInput,
    ) -> io::Result<()> {
        let mut mailbox = self.mailbox.lock().await;
        if mail.is_recorded() {
            return Ok(());
        }
        let id = mail.id.as_ref().ok_or_else(|| io::Error::other("stale follow-up has no identity"))?;
        if let Some(storage) = &mut mailbox.storage {
            if !storage.reclamation_is_deferred(id) {
                storage.record_stale_followups(rollout, std::slice::from_ref(id)).await?;
                storage.defer_reclamation(id);
            }
            let next = storage.snapshot_for_update();
            if let MailboxSaveOutcome::InstalledWithoutParentSync(error) = storage.save(next).await? {
                return Err(error);
            }
        }
        mail.mark_recorded();
        if mailbox.storage.is_none() {
            mailbox.transient_consumed_ids.insert(id.clone());
        }
        if let Some(outstanding) = mailbox.seen_communication_ids.get_mut(id) {
            *outstanding = false;
        }
        mailbox.validation_origins.remove(id);
        mailbox.pending_mails.retain(|(mail, _)| !mail.is_recorded());
        mailbox.bytes = mailbox.pending_mails.iter().map(|(_, bytes)| *bytes).sum();
        compact_seen_mailbox_ids(&mut mailbox, self.max_seen_mailbox_communication_ids);
        Ok(())
    }

    pub(super) async fn acknowledge_mailbox_communication(&self, communication: &InterAgentCommunication) {
        let mut mailbox = self.mailbox.lock().await;
        if let Some(id) = &communication.id {
            if mailbox.storage.is_none() && communication.progress.is_none() {
                mailbox.transient_consumed_ids.insert(id.clone());
            }
            if let Some(storage) = &mut mailbox.storage {
                if communication.progress.is_none() {
                    storage.remember_consumed_identity(id).await;
                }
                storage.defer_reclamation(id);
                if storage.has_reclamation_debt() {
                    let next = storage.snapshot_for_update();
                    match storage.save(next).await {
                        Ok(MailboxSaveOutcome::Durable) => {}
                        Ok(MailboxSaveOutcome::InstalledWithoutParentSync(error)) => {
                            tracing::warn!(%error, "mailbox reclamation installed without confirmed parent sync");
                        }
                        Err(error) => {
                            // The receiver record is already durable. Retry
                            // removal on a later save of this storage generation.
                            tracing::warn!(%error, "mailbox envelope reclamation deferred");
                        }
                    }
                }
            }
            if let Some(outstanding) = mailbox.seen_communication_ids.get_mut(id) { *outstanding = false; }
            mailbox.validation_origins.remove(id);
        }
        compact_seen_mailbox_ids(&mut mailbox, self.max_seen_mailbox_communication_ids);
    }

    // Observe both queues atomically when the caller needs both. If a
    // persistence operation owns the mailbox, wait without pinning recovery:
    // steering and injection also need recovery and may hold the active turn.
    async fn observe_recovery_and_mailbox<T>(
        &self,
        from_recovery: fn(&TurnInputQueue) -> Option<T>,
        from_both: fn(&TurnInputQueue, &MailboxState) -> T,
    ) -> T {
        loop {
            {
                let recovered = self.startup_recovery_items.lock().await;
                if let Some(observed) = from_recovery(&recovered) {
                    return observed;
                }
                if let Ok(mailbox) = self.mailbox.try_lock() {
                    return from_both(&recovered, &mailbox);
                }
            }
            // Use our fair turn at the mailbox lock even if more writers are
            // queued. Try recovery without waiting in reverse lock order.
            let mailbox = self.mailbox.lock().await;
            if let Ok(recovered) = self.startup_recovery_items.try_lock() {
                return from_recovery(&recovered).unwrap_or_else(|| from_both(&recovered, &mailbox));
            }
        }
    }

    pub(crate) async fn has_pending_mailbox_items(&self) -> bool {
        self.observe_recovery_and_mailbox(
            |recovered| {
                recovered
                    .iter()
                    .any(|item| matches!(item, TurnInput::InterAgentCommunication(_)))
                    .then_some(true)
            },
            |_, mailbox| !mailbox.pending_mails.is_empty(),
        )
        .await
    }

    /// Authors of queued mail, recovered input first, without consuming it.
    pub(crate) async fn pending_mailbox_authors(&self) -> Vec<codex_protocol::AgentPath> {
        self.observe_recovery_and_mailbox(
            |_| None,
            |recovered, mailbox| {
                recovered
                    .iter()
                    .filter_map(|item| match item {
                        TurnInput::InterAgentCommunication(mail) => Some(mail.author.clone()),
                        _ => None,
                    })
                    .chain(mailbox.pending_mails.iter().map(|(mail, _)| mail.author.clone()))
                    .collect()
            },
        )
        .await
    }

    pub(crate) async fn has_trigger_turn_mailbox_items(&self) -> bool {
        self.observe_recovery_and_mailbox(
            |recovered| {
                recovered
                    .iter()
                    .any(|item| matches!(item, TurnInput::InterAgentCommunication(mail) if mail.can_start_turn()))
                    .then_some(true)
            },
            |_, mailbox| mailbox.pending_mails.iter().any(|(mail, _)| mail.can_start_turn()),
        )
        .await
    }

    /// Whether recovered input should start a new turn once the current turn releases its
    /// terminal fence. User input was already accepted as turn work, while mailbox input still
    /// honors its explicit `trigger_turn` policy.
    pub(crate) async fn has_pending_turn_start_work(&self) -> bool {
        self.observe_recovery_and_mailbox(
            |recovered| {
                recovered
                    .iter()
                    .any(|item| {
                        matches!(item, TurnInput::UserInput { content, .. } if !content.is_empty())
                            || matches!(item, TurnInput::InterAgentCommunication(mail) if mail.can_start_turn())
                    })
                    .then_some(true)
            },
            |_, mailbox| mailbox.pending_mails.iter().any(|(mail, _)| mail.can_start_turn()),
        )
        .await
    }

    /// Restores already-admitted input owned by a taskless startup placeholder
    /// that was cancelled before a supervisor could take ownership. Restored
    /// items precede work accepted after the cancellation.
    pub(crate) async fn restore_transferred_startup_input(&self, input: Vec<TurnInput>) {
        if input.is_empty() {
            return;
        }
        self.restore_startup_input_groups(vec![(None, input)]).await;
    }

    pub(super) async fn restore_receipted_startup_input(&self, input: Vec<(String, Vec<TurnInput>)>) {
        self.restore_startup_input_groups(input.into_iter().map(|(id, input)| (Some(id), input)).collect()).await;
    }

    async fn restore_startup_input_groups(&self, groups: Vec<(Option<String>, Vec<TurnInput>)>) {
        // Size payloads before taking either recovery lock. Cancellation can
        // change during sizing, so filter live starts at publication as before.
        let mut groups = groups
            .into_iter()
            .map(|(id, items)| {
                let items = items
                    .into_iter()
                    .map(|item| {
                        let bytes = turn_input_size_bytes(&item);
                        (item, bytes)
                    })
                    .collect::<Vec<_>>();
                (id, items)
            })
            .collect::<Vec<_>>();
        let mut recovered = self.startup_recovery_items.lock().await;
        // Once recovery ownership is acquired, marker and item publication have
        // no cancellation point. A failed startup cannot strand a seen marker.
        let mut receipts = self.input_receipt_ids.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut new_ids = Vec::new();
        let mut restored = TurnInputQueue::default();
        for (id, items) in &mut groups {
            if id.as_ref().is_some_and(|id| receipts.contains(id)) {
                continue;
            }
            for (item, bytes) in items.extract_if(.., |(item, _)| item.is_unsettled()) {
                restored.bytes = restored.bytes.saturating_add(bytes);
                restored.items.push(item);
            }
            new_ids.extend(id.take());
        }
        restored.append(&mut recovered);
        receipts.extend(new_ids);
        *recovered = restored;
        drop(receipts);
        let activity = if recovered.iter().any(TurnInput::is_steering_input) {
            Some(InputQueueActivity::Steer)
        } else if recovered.iter().any(
            |item| matches!(item, TurnInput::InterAgentCommunication(mail) if mail.can_start_turn()),
        ) {
            Some(InputQueueActivity::Mailbox)
        } else {
            None
        };
        let agent_activity = activity.or_else(|| {
            recovered
                .iter()
                .any(|item| matches!(item, TurnInput::InterAgentCommunication(_)))
                .then_some(InputQueueActivity::Mailbox)
        });
        drop(recovered);
        // Duplicates and cancelled starts can own large payloads.
        drop(groups);
        if let Some(activity) = agent_activity {
            self.agent_activity_tx.send_replace(activity);
        }
        if let Some(activity) = activity {
            self.activity_tx.send_replace(activity);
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
        let mail = in_flight.items.into_iter().map(|(item, _)| item).chain(pending.items).filter_map(|item| {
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
        let bytes = input
            .iter()
            .map(turn_input_size_bytes)
            .fold(0usize, usize::saturating_add);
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
        let bytes = input
            .iter()
            .map(turn_input_size_bytes)
            .fold(0usize, usize::saturating_add);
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

    #[expect(
        clippy::await_holding_invalid_type,
        reason = "queue ownership and the taskless turn reservation must remain atomic"
    )]
    pub(crate) async fn transfer_pending_input_to_turn_state(
        &self,
        active_turn: &Mutex<Option<ActiveTurn>>,
        expected_turn_state: &Arc<Mutex<TurnState>>,
        pending_work_start: bool,
        select_validation_origin: bool,
    ) -> Option<TransferredStartupInput> {
        let (_active, mut recovered, mut turn_state, mut mailbox) = loop {
            {
                let active = active_turn.lock().await;
                active.as_ref().filter(|turn| {
                    turn.task.is_none()
                        && turn.terminal.is_none()
                        && Arc::ptr_eq(&turn.turn_state, expected_turn_state)
                })?;
                let recovered = self.startup_recovery_items.lock().await;
                let turn_state = expected_turn_state.lock().await;
                if !turn_state.accepts_mailbox_delivery_for_current_turn() {
                    break (active, recovered, turn_state, None);
                }
                if let Ok(mailbox) = self.mailbox.try_lock() {
                    break (active, recovered, turn_state, Some(mailbox));
                }
            }
            // Leave the reservation interruptible while a durable write owns
            // the mailbox. Verify the exact reservation again before transfer.
            drop(self.mailbox.lock().await);
        };

        // Keep accepted items in their owning queues until every lock is held.
        // No cancellation point may separate removal from destination insertion.
        let mut input = if mailbox.is_some() {
            std::mem::take(&mut *recovered)
        } else {
            recovered.take_non_mail()
        };
        input.append(&mut turn_state.pending_input);
        if let Some(mailbox) = mailbox.as_mut() {
            self.transfer_mailbox_prefix(mailbox, &mut input);
        }
        let mut selected = TransferredStartupInput {
            has_start_work: false,
            followup_wake: None,
            tool_followup_mail: None,
            validation_origin: None,
        };
        if pending_work_start {
            // Select wake authority and validation provenance together. Only
            // the first eligible transferred input can delegate scope; a
            // passive response still cuts off provenance as before.
            let mut select_origin = select_validation_origin;
            for item in input.iter() {
                match item {
                    TurnInput::InterAgentCommunication(mail) if mail.can_start_turn() => {
                        selected.has_start_work = true;
                        selected.followup_wake = mail.followup_wake.clone();
                        selected.tool_followup_mail = mail.is_tool_followup().then(|| mail.clone());
                        if select_origin {
                            selected.validation_origin = mailbox.as_ref().and_then(|mailbox| {
                                mail.id.as_ref().and_then(|id| mailbox.validation_origins.get(id))
                            }).cloned();
                        }
                        break;
                    }
                    TurnInput::UserInput { content, .. } if !content.is_empty() => {
                        selected.has_start_work = true;
                        break;
                    }
                    TurnInput::ResponseItem(_) => select_origin = false,
                    _ => {}
                }
            }
            // A trigger behind a bounded FIFO prefix can still wake the child
            // to drain that prefix. It does not confer validation provenance.
            if !selected.has_start_work && let Some(mail) = mailbox.as_ref().and_then(|mailbox| {
                mailbox.pending_mails.iter().map(|(mail, _)| mail).find(|mail| mail.can_start_turn())
            }) {
                selected.has_start_work = true;
                selected.followup_wake = mail.followup_wake.clone();
                selected.tool_followup_mail = mail.is_tool_followup().then(|| mail.clone());
            }
        }
        turn_state.pending_input = input;
        Some(selected)
    }

    /// Called under the startup admission lock, immediately before worker
    /// installation. Earlier recovery and taskless input precede the new prompt.
    pub(crate) async fn prepare_initial_input(
        &self,
        state: &Mutex<TurnState>,
        input: Vec<TurnInput>,
    ) -> Vec<TurnInput> {
        let mut state = state.lock().await;
        let mut earlier = std::mem::take(&mut state.pending_input);
        earlier.append(&mut TurnInputQueue::from_items(input));
        earlier.retain_live_starts();
        state.input_in_flight.retain_batch(&earlier.items, earlier.bytes);
        earlier.items
    }

    fn transfer_mailbox_prefix(&self, mailbox: &mut MailboxState, input: &mut TurnInputQueue) {
        while let Some((_, bytes)) = mailbox.pending_mails.front() {
            if input.items.len() >= self.max_pending_turn_input_items
                || input.bytes.saturating_add(*bytes) > self.max_pending_turn_input_bytes
            {
                break;
            }
            let Some((mail, bytes)) = mailbox.pending_mails.pop_front() else {
                break;
            };
            mailbox.bytes -= bytes;
            input.bytes += bytes;
            input.items.push(TurnInput::InterAgentCommunication(mail));
        }
    }


    #[expect(
        clippy::await_holding_invalid_type,
        reason = "Acquire all owners in recovery -> turn-state -> mailbox order before moving accepted mail"
    )]
    pub(crate) async fn take_initial_mailbox_for_state(
        &self,
        state: Option<&Mutex<TurnState>>,
        initial_input: &[TurnInput],
        retain_for_recording: bool,
    ) -> Vec<TurnInput> {
        let initial_bytes = initial_input.iter().map(turn_input_size_bytes)
            .fold(0usize, usize::saturating_add);
        let mut output = TurnInputQueue { items: Vec::new(), bytes: initial_bytes };
        let (mut recovered, mut turn, mut mailbox) = loop {
            {
                let recovered = self.startup_recovery_items.lock().await;
                let turn = match state {
                    Some(state) => Some(state.lock().await),
                    None => None,
                };
                if turn.as_ref().is_some_and(|turn| !turn.accepts_mailbox_delivery_for_current_turn()) {
                    return Vec::new();
                }
                if let Ok(mailbox) = self.mailbox.try_lock() {
                    break (recovered, turn, mailbox);
                }
            }
            drop(self.mailbox.lock().await);
        };
        let take_owned_mail = |source: &mut TurnInputQueue, output: &mut TurnInputQueue| {
            let mut admitted_items = initial_input.len().saturating_add(output.items.len());
            let mut admitted_bytes = output.bytes;
            let mut fits = true;
            // Compact retained steering input once, without shifting its tail
            // for every extracted mail. Stop admission at the first full mail.
            output.items.extend(source.items.extract_if(.., |item| {
                if !fits || !matches!(item, TurnInput::InterAgentCommunication(_)) {
                    return false;
                }
                let bytes = turn_input_size_bytes(item);
                if admitted_items >= self.max_pending_turn_input_items
                    || admitted_bytes.saturating_add(bytes) > self.max_pending_turn_input_bytes
                {
                    fits = false;
                    return false;
                }
                admitted_items += 1;
                admitted_bytes += bytes;
                true
            }));
            source.bytes -= admitted_bytes - output.bytes;
            output.bytes = admitted_bytes;
            fits
        };
        if !take_owned_mail(&mut recovered, &mut output) {
            if retain_for_recording && let Some(turn) = turn.as_mut() {
                turn.input_in_flight.retain_batch(&output.items, output.bytes - initial_bytes);
            }
            return output.items;
        }
        if let Some(turn) = turn.as_mut()
            && !take_owned_mail(&mut turn.pending_input, &mut output)
        {
            if retain_for_recording {
                turn.input_in_flight.retain_batch(&output.items, output.bytes - initial_bytes);
            }
            return output.items;
        }
        while let Some((_, bytes)) = mailbox.pending_mails.front() {
            if initial_input.len().saturating_add(output.items.len())
                >= self.max_pending_turn_input_items
                || output.bytes.saturating_add(*bytes) > self.max_pending_turn_input_bytes
            {
                break;
            }
            let Some((mail, bytes)) = mailbox.pending_mails.pop_front() else {
                break;
            };
            mailbox.bytes -= bytes;
            output.bytes += bytes;
            output.items.push(TurnInput::InterAgentCommunication(mail));
        }
        if retain_for_recording && let Some(turn) = turn.as_mut() {
            turn.input_in_flight.retain_batch(&output.items, output.bytes - initial_bytes);
        }
        output.items
    }

    /// Apply the same per-batch bound when a public injection records
    /// directly into idle history instead of entering the active queue.
    pub(crate) fn check_response_item_batch(
        &self,
        items: &[ResponseItem],
    ) -> Result<(), PendingInputAdmissionError> {
        if items.len() > self.max_pending_turn_input_items
            || items
                .iter()
                .map(serialized_size)
                .fold(0usize, usize::saturating_add)
                > self.max_pending_turn_input_bytes
        {
            return Err(PendingInputAdmissionError {
                max_items: self.max_pending_turn_input_items,
                max_bytes: self.max_pending_turn_input_bytes,
            });
        }
        Ok(())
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
        let byte_count = recovered
            .bytes
            .saturating_add(active.bytes)
            .saturating_add(incoming_bytes);
        if item_count > self.max_pending_turn_input_items
            || byte_count > self.max_pending_turn_input_bytes
        {
            return Err(PendingInputAdmissionError {
                max_items: self.max_pending_turn_input_items,
                max_bytes: self.max_pending_turn_input_bytes,
            });
        }
        Ok(())
    }


    #[expect(
        clippy::await_holding_invalid_type,
        reason = "Both queues must be locked before draining to preserve input if acquisition is cancelled"
    )]
    pub(crate) async fn recover_pending_input_for_turn_state(
        &self,
        turn_state: &Mutex<TurnState>,
        suppress_mail_start: bool,
    ) -> bool {
        let mut recovered = self.startup_recovery_items.lock().await;
        let mut turn_state = turn_state.lock().await;
        let has_input =
            !turn_state.input_in_flight.is_empty() || !turn_state.pending_input.items.is_empty();
        let mut in_flight = std::mem::take(&mut turn_state.input_in_flight).into_queue();
        if suppress_mail_start {
            for item in in_flight.items.iter_mut().chain(&mut turn_state.pending_input.items) {
                if let TurnInput::InterAgentCommunication(mail) = item {
                    mail.may_start_turn = false;
                }
            }
        }
        // The in-flight items precede the recovery suffix left by the drain.
        in_flight.append(&mut recovered);
        in_flight.append(&mut turn_state.pending_input);
        *recovered = in_flight;
        has_input
    }


    #[expect(
        clippy::await_holding_invalid_type,
        reason = "Every queue owner must be held before draining so cancelled acquisition preserves accepted input"
    )]
    pub(crate) async fn take_pending_for_state(
        &self,
        state: Option<&Mutex<TurnState>>,
        retain_for_recording: bool,
    ) -> Vec<TurnInput> {
        // Acquire every required queue before removing accepted input. Cancellation while
        // waiting for any lock must leave all input available to the next consumer.
        // Match active-turn injection's active -> recovery -> turn-state lock order.
        let (mut recovered, mut turn_state, mut mailbox) = loop {
            {
                let recovered = self.startup_recovery_items.lock().await;
                let turn_state = match state {
                    Some(state) => Some(state.lock().await),
                    None => None,
                };
                if turn_state.as_ref().is_some_and(|state| !state.accepts_mailbox_delivery_for_current_turn()) {
                    break (recovered, turn_state, None);
                }
                if let Ok(mailbox) = self.mailbox.try_lock() {
                    break (recovered, turn_state, Some(mailbox));
                }
            }
            drop(self.mailbox.lock().await);
        };

        let accepts_mailbox_delivery = mailbox.is_some();
        let mut input = if mailbox.is_some() {
            std::mem::take(&mut *recovered)
        } else {
            recovered.take_non_mail()
        };
        if let Some(turn_state) = turn_state.as_mut() {
            if accepts_mailbox_delivery {
                input.append(&mut turn_state.pending_input);
            } else {
                input.append(&mut turn_state.pending_input.take_non_mail());
            }
        }
        if let Some(mailbox) = mailbox.as_mut() {
            self.transfer_mailbox_prefix(mailbox, &mut input);
        }
        input.retain_live_starts();
        if retain_for_recording && let Some(turn_state) = turn_state.as_mut() {
            turn_state
                .input_in_flight
                .retain_batch(&input.items, input.bytes);
        }
        // All steering in these queues is now owned by the history recording
        // transaction. Later arrivals cannot acquire this request's authority.
        if retain_for_recording {
            let mut intent = self
                .user_intent
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            intent.incorporated = intent.accepted;
        }
        input.items
    }

    #[expect(
        clippy::await_holding_invalid_type,
        reason = "active turn checks and turn state reads must remain atomic"
    )]
    pub(crate) async fn has_pending_input(&self, active_turn: &Mutex<Option<ActiveTurn>>) -> bool {
        if self
            .startup_recovery_items
            .lock()
            .await
            .iter()
            .any(TurnInput::requires_turn_continuation)
        {
            return true;
        }
        let (has_turn_pending_input, accepts_mailbox_delivery) = {
            let active = active_turn.lock().await;
            match active.as_ref() {
                Some(active_turn) => {
                    let turn_state = active_turn.turn_state.lock().await;
                    (
                        turn_state
                            .pending_input
                            .items
                            .iter()
                            .any(TurnInput::requires_turn_continuation),
                        turn_state.accepts_mailbox_delivery_for_current_turn(),
                    )
                }
                None => (false, true),
            }
        };
        if has_turn_pending_input {
            return true;
        }
        if !accepts_mailbox_delivery {
            return false;
        }
        self.has_trigger_turn_mailbox_items().await
    }
}

fn compact_seen_mailbox_ids(mailbox: &mut MailboxState, max_seen_ids: usize) {
    let mut remaining = mailbox.seen_communication_id_order.len();
    while mailbox.seen_communication_id_order.len() > max_seen_ids && remaining > 0 {
        remaining -= 1;
        let Some(expired_id) = mailbox.seen_communication_id_order.pop_front() else {
            break;
        };
        // Protect ownership transfers and failed history recording too. Queue
        // removal alone does not acknowledge delivery.
        if mailbox.seen_communication_ids.get(&expired_id) == Some(&true) {
            mailbox.seen_communication_id_order.push_back(expired_id);
        } else {
            mailbox.seen_communication_ids.remove(&expired_id);
        }
    }
}

fn seed_mailbox_progress(mailbox: &mut MailboxState, communication: &InterAgentCommunication) {
    if !communication.trigger_turn
        && let Some(progress) = &communication.progress
        && let Some(key) = progress_key(communication)
    {
        mailbox.progress_revisions.entry(key)
            .and_modify(|seen| *seen = (*seen).max(progress.revision))
            .or_insert(progress.revision);
    }
}

fn progress_key(mail: &InterAgentCommunication) -> Option<(codex_protocol::AgentPath, codex_protocol::AgentPath, String, String)> {
    mail.progress.as_ref().map(|progress| (mail.author.clone(), mail.recipient.clone(), progress.task_id.clone(), progress.attempt_id.clone()))
}

#[derive(Hash)]
struct ProgressQuery<'a> {
    author: &'a codex_protocol::AgentPath,
    recipient: &'a codex_protocol::AgentPath,
    task: &'a str,
    attempt: &'a str,
}

impl indexmap::Equivalent<(codex_protocol::AgentPath, codex_protocol::AgentPath, String, String)> for ProgressQuery<'_> {
    fn equivalent(&self, key: &(codex_protocol::AgentPath, codex_protocol::AgentPath, String, String)) -> bool {
        &key.0 == self.author && &key.1 == self.recipient && key.2 == self.task && key.3 == self.attempt
    }
}

fn progress_key_matches(mail: &InterAgentCommunication, key: &ProgressQuery<'_>) -> bool {
    &mail.author == key.author && &mail.recipient == key.recipient && mail.progress.as_ref().is_some_and(|progress|
        progress.task_id == key.task && progress.attempt_id == key.attempt)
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
        let bytes = items
            .iter()
            .map(turn_input_size_bytes)
            .fold(0usize, usize::saturating_add);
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

