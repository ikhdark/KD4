use super::*;

impl InputQueue {
    /// Restores already-admitted input owned by a taskless startup placeholder
    /// that was cancelled before a supervisor could take ownership. Restored
    /// items precede work accepted after the cancellation.
    pub(crate) async fn restore_transferred_startup_input(&self, input: Vec<TurnInput>) {
        if input.is_empty() {
            return;
        }
        self.restore_startup_input_groups(vec![(None, input)]).await;
    }

    pub(in crate::session) async fn restore_receipted_startup_input(&self, input: Vec<(String, Vec<TurnInput>)>) {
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
}

impl InputQueue {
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
}

impl InputQueue {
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
