use super::*;
use crate::agent::control::MailboxTaskMessage;
use crate::session::mailbox_storage::MailboxSaveOutcome;
use crate::session::received_agent_mail::FOLLOWUP_TASK_STORE_UNAVAILABLE;

const PROGRESS_IDENTITY_REQUIRED: &str =
    "progress requires an identified, queue-only snapshot with nonempty task_id/attempt_id (at most 256 bytes) and an exact JavaScript integer revision";
const ADMISSION_BACKLOG_FULL: &str =
    "session mailbox admission backlog is full; retry after pending admissions finish";
const FOLLOWUP_ATTEMPT_INACTIVE: &str =
    "follow-up's admitted typed attempt is no longer active; recover the current task before sending a correction";
const PROGRESS_IDENTITIES_FULL: &str =
    "mailbox progress identity capacity reached; no existing revision watermark was discarded; send nonreplaceable information without progress metadata";

impl InputQueue {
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

    pub(in crate::session) async fn enqueue_mailbox_communication_with_origin(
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
                PROGRESS_IDENTITY_REQUIRED.into(),
            ));
        }
        let staging_full = || codex_protocol::error::CodexErr::InvalidRequest(
            ADMISSION_BACKLOG_FULL.into(),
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
                    FOLLOWUP_ATTEMPT_INACTIVE.into(),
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
                PROGRESS_IDENTITIES_FULL.into(),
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
    pub(in crate::session) async fn attach_mailbox_storage(
        &self,
        home: std::path::PathBuf,
        session: &crate::session::Session,
        owner: &Arc<crate::session::session::SessionStorageOwnership>,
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
        let crate::session::mailbox_storage::MailboxRolloutFacts { mut recorded, typed_turns } =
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
                        .ok_or_else(|| io::Error::other(FOLLOWUP_TASK_STORE_UNAVAILABLE))?;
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
                tracing::warn!(target: "codex_core::session::input_queue", %error, "mailbox reconciliation installed without confirmed parent sync");
            }
            if migrated_tombstones != 0 {
                tracing::debug!(target: "codex_core::session::input_queue", %id, migrated_tombstones, remaining_snapshot_tombstones = 0,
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

    pub(in crate::session) async fn seed_mailbox_progress(&self, communications: Vec<InterAgentCommunication>) {
        let mut mailbox = self.mailbox.lock().await;
        for communication in communications {
            seed_mailbox_progress(&mut mailbox, &communication);
        }
    }

    /// Dispose of stale acknowledged mail without writing its message to
    /// conversation history. Keep the retry fence across process recovery.
    pub(in crate::session) async fn discard_stale_followup(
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

    pub(in crate::session) async fn acknowledge_mailbox_communication(&self, communication: &InterAgentCommunication) {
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
                            tracing::warn!(target: "codex_core::session::input_queue", %error, "mailbox reclamation installed without confirmed parent sync");
                        }
                        Err(error) => {
                            // The receiver record is already durable. Retry
                            // removal on a later save of this storage generation.
                            tracing::warn!(target: "codex_core::session::input_queue", %error, "mailbox envelope reclamation deferred");
                        }
                    }
                }
            }
            if let Some(outstanding) = mailbox.seen_communication_ids.get_mut(id) { *outstanding = false; }
            mailbox.validation_origins.remove(id);
        }
        compact_seen_mailbox_ids(&mut mailbox, self.max_seen_mailbox_communication_ids);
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
