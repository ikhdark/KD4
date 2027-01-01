use super::*;
use crate::agent::control::MailboxTaskMessage;
use crate::session::mailbox_storage::MailboxSaveOutcome;
use crate::session::received_agent_mail::FOLLOWUP_TASK_STORE_UNAVAILABLE;

const ADMISSION_BACKLOG_FULL: &str =
    "the recipient is still taking in other messages after 5 s; send this one again later";
const ADMISSION_WAIT: std::time::Duration = std::time::Duration::from_secs(5);
const FOLLOWUP_ATTEMPT_INACTIVE: &str =
    "this attempt of the task ended before the message arrived, so nobody got it";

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
        let staging_full = || codex_protocol::error::CodexErr::InvalidRequest(
            ADMISSION_BACKLOG_FULL.into(),
        );
        // Other admissions settle within moments. A full mailbox is another matter: only its reader
        // can empty it, so that stays a refusal.
        let deadline = tokio::time::Instant::now() + ADMISSION_WAIT;
        let item_permit = tokio::time::timeout_at(
            deadline, Arc::clone(&self.mailbox_staging_items).acquire_owned(),
        ).await.map_err(|_| staging_full())?.map_err(|_| staging_full())?;
        let bytes = serialized_size(&communication);
        let staged_bytes = if bytes > self.max_pending_turn_input_bytes {
            // Oversized mail can still acknowledge an already seen ID. That
            // path neither reads the body nor applies admission effects, so do
            // not stage that body.
            communication.content = String::new();
            communication.encrypted_content = None;
            communication.internal_chat_message_metadata_passthrough = None;
            task_message = None;
            serialized_size(&communication)
        } else {
            bytes
        };
        if staged_bytes > self.max_pending_turn_input_bytes {
            return Err(self.mailbox_full_error());
        }
        let byte_count = u32::try_from(staged_bytes).map_err(|_| staging_full())?;
        let byte_permit = tokio::time::timeout_at(
            deadline, Arc::clone(&self.mailbox_staging_bytes).acquire_many_owned(byte_count),
        ).await.map_err(|_| staging_full())?.map_err(|_| staging_full())?;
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
        if mailbox.pending_mails.len() >= self.max_pending_mailbox_communications
            || mailbox.bytes.saturating_add(bytes) > self.max_pending_turn_input_bytes
        {
            return Err(self.mailbox_full_error());
        }
        let mut parent_sync_error = None;
        if let Some(storage) = &mut mailbox.storage {
            let mut next = storage.snapshot_for_update();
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
        // before publishing the mail or acknowledging it. Duplicates never
        // reach this commit.
        mail.followup_wake = task_message.and_then(MailboxTaskMessage::accept);
        if parent_sync_error.is_some() {
            // The file already owns this envelope; mirror it once, but do not
            // grant a scheduling permit or a durable ACK.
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
        let crate::session::mailbox_storage::MailboxRolloutFacts { recorded, typed_turns } =
            storage.recorded_ids(rollout).await?;
        let was_recorded = |mail: &InterAgentCommunication| {
            mail.id.as_ref().is_some_and(|id| recorded.contains(id))
        };
        let mut next = storage.snapshot.clone();
        next.pending.retain(|mail| !was_recorded(mail));
        next.typed_followups.retain(|id, _| !recorded.contains(id));
        if next.pending.len() != storage.snapshot.pending.len() {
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
        }

        if !same_generation {
            // Never discard non-mail input recovered by the existing warm path.
            *recovered = recovered.take_non_mail();
            *mailbox = MailboxState::default();
            for communication in &storage.snapshot.pending {
                let Some(id) = communication.id.as_ref() else {
                    unreachable!("snapshot envelope has an id");
                };
                mailbox.seen_communication_ids.insert(id.clone(), true);
                mailbox.seen_communication_id_order.push_back(id.clone());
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
            if mailbox.storage.is_none() {
                mailbox.transient_consumed_ids.insert(id.clone());
            }
            if let Some(storage) = &mut mailbox.storage {
                storage.remember_consumed_identity(id).await;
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
