use super::*;

impl InputQueue {
    pub(crate) fn incorporated_user_intent_epoch(&self) -> u64 {
        self.user_intent
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .incorporated
    }

    pub(in crate::session) fn is_current_user_intent(&self, authoring_epoch: u64) -> bool {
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
    pub(in crate::session) fn has_pending_user_intent(&self) -> bool {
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
    ) -> (
        watch::Receiver<InputQueueActivity>,
        Option<InputQueueActivity>,
    ) {
        let activity_rx = self.activity_tx.subscribe();
        let pending_activity = self.pending_activity(turn_state).await;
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
        let mut pending = self.pending_activity(turn_state).await;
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
        } else {
            None
        }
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

    pub(crate) async fn pending_passive_mail(&self) -> Vec<codex_protocol::protocol::InterAgentCommunication> {
        self.observe_recovery_and_mailbox(
            |_| None,
            |recovered, mailbox| {
                recovered.iter().filter_map(|item| match item {
                    TurnInput::InterAgentCommunication(mail) => Some(mail),
                    _ => None,
                }).chain(mailbox.pending_mails.iter().map(|(mail, _)| mail))
                    .filter(|mail| !mail.trigger_turn && !mail.is_recorded())
                    .map(|mail| mail.communication.clone()).collect()
            },
        ).await
    }

    /// Whether the message with this ID is still to be read.
    pub(crate) async fn has_unread_message(&self, id: &str) -> bool {
        self.pending_passive_mail().await.iter()
            .any(|mail| mail.id.as_ref().is_some_and(|known| known.as_str() == id))
    }

    /// The author of every message that no turn has taken yet.
    pub(in crate::session) async fn waiting_mail_authors(&self) -> Vec<String> {
        let mailbox = self.mailbox.lock().await;
        mailbox.pending_mails.iter().filter(|(mail, _)| !mail.is_recorded())
            .map(|(mail, _)| mail.author.to_string()).collect()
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
}
