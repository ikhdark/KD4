use super::*;
use crate::context::ApprovedCommandPrefixSaved;
use codex_protocol::approvals::ExecPolicyAmendment;
use codex_protocol::approvals::NetworkPolicyRuleAction;
use codex_protocol::models::AdditionalPermissionProfile;
use codex_protocol::models::format_allow_prefixes;
use codex_protocol::request_permissions::PermissionGrantScope;
use codex_protocol::request_permissions::RequestPermissionProfile;
use codex_protocol::request_permissions::RequestPermissionsArgs;
use codex_protocol::request_permissions::RequestPermissionsEvent;
use codex_protocol::request_permissions::UriAdditionalPermissionProfile;
use codex_sandboxing::policy_transforms::intersect_uri_permission_profiles;
use codex_sandboxing::policy_transforms::merge_uri_permission_profiles;
use crate::exec_policy::ExecPolicyUpdateError;
use crate::state::PendingRequestPermissions;
use codex_protocol::protocol::ApplyPatchApprovalRequestEvent;
use codex_protocol::protocol::ExecApprovalRequestEvent;
use codex_protocol::protocol::NetworkApprovalContext;

pub(crate) enum PendingApproval {
    Command {
        offered_decisions: Vec<ReviewDecision>,
        sender: oneshot::Sender<ReviewDecision>,
    },
    Patch(oneshot::Sender<ReviewDecision>),
}

impl PendingApproval {
    pub(crate) fn is_closed(&self) -> bool {
        match self {
            Self::Command { sender, .. } | Self::Patch(sender) => sender.is_closed(),
        }
    }

    pub(super) fn admit_decision(
        self,
        approval_id: &str,
        decision: ReviewDecision,
    ) -> (oneshot::Sender<ReviewDecision>, ReviewDecision) {
        match self {
            Self::Command {
                offered_decisions,
                sender,
            } => {
                // Denials and cancellations need no offer. All grants and policy
                // changes must match the complete offered decision, including its payload.
                let decision = if matches!(decision, ReviewDecision::Denied | ReviewDecision::Abort)
                    || offered_decisions.contains(&decision)
                {
                    decision
                } else {
                    warn!(target: "codex_core::session",
                        approval_id,
                        decision = decision.to_opaque_string(),
                        "denying unoffered command approval decision"
                    );
                    ReviewDecision::Denied
                };
                (sender, decision)
            }
            Self::Patch(sender) => (sender, decision),
        }
    }
}

fn interactive_approval_owner(
    active: Option<&crate::state::ActiveTurn>,
    turn_id: &str,
) -> Option<CancellationToken> {
    let active = active?;
    let task = active.task.as_ref()?;
    let terminal = active.terminal.as_ref()?;
    (task.turn_context.sub_id == turn_id
        && terminal.turn_id() == turn_id
        && !terminal.interrupt_pending()
        && !terminal.interaction_released()
        && !task.cancellation_token.is_cancelled())
    .then(|| task.cancellation_token.clone())
}

impl Session {
    /// Adds an execpolicy amendment to both the in-memory and on-disk policies so future
    /// commands can use the newly approved prefix.
    pub(crate) async fn persist_execpolicy_amendment(
        &self,
        amendment: &ExecPolicyAmendment,
    ) -> Result<(), ExecPolicyUpdateError> {
        let codex_home = self
            .state
            .lock()
            .await
            .session_configuration
            .codex_home()
            .clone();

        self.services
            .exec_policy
            .append_amendment_and_update(&codex_home, amendment)
            .await?;

        Ok(())
    }

    pub(crate) async fn turn_context_for_sub_id(&self, sub_id: &str) -> Option<Arc<TurnContext>> {
        let active = self.active_turn.lock().await;
        active
            .as_ref()
            .and_then(|turn| turn.task.as_ref())
            .filter(|task| task.turn_context.sub_id == sub_id)
            .map(|task| Arc::clone(&task.turn_context))
    }

    pub(crate) async fn record_execpolicy_amendment_message(
        self: &Arc<Self>,
        sub_id: &str,
        amendment: &ExecPolicyAmendment,
    ) {
        let Some(prefixes) = format_allow_prefixes(vec![amendment.command.clone()]) else {
            warn!(target: "codex_core::session", "execpolicy amendment for {sub_id} had no command prefix");
            return;
        };
        let message: ResponseItem =
            ContextualUserFragment::into(ApprovedCommandPrefixSaved::new(prefixes));
        let turn_context = self.turn_context_for_sub_id(sub_id).await;
        if let Err(error) = self
            .inject_internal_no_new_turn(vec![message], turn_context.as_ref())
            .await
        {
            self.send_event_raw(Event {
                id: sub_id.to_string(),
                msg: EventMsg::Warning(codex_protocol::protocol::WarningEvent {
                    message: format!("Saved policy notification was not delivered: {error}"),
                }),
            })
            .await;
        }
    }

    /// Emit an exec approval request event and await the user's decision.
    ///
    /// The request is keyed by `call_id` + `approval_id` so matching responses
    /// are delivered to the correct in-flight turn. If the pending approval is
    /// cleared before a response arrives, treat it as an abort so interrupted
    /// turns do not continue on a synthetic denial.
    ///
    /// Note that if `available_decisions` is `None`, then the other fields will
    /// be used to derive the available decisions via
    /// [ExecApprovalRequestEvent::default_available_decisions].
    #[allow(clippy::too_many_arguments)]
    #[expect(
        clippy::await_holding_invalid_type,
        reason = "active turn checks and turn state updates must remain atomic"
    )]
    pub async fn request_command_approval<Cwd>(
        &self,
        turn_context: &TurnContext,
        call_id: String,
        approval_id: Option<String>,
        environment_id: Option<String>,
        command: Vec<String>,
        cwd: Cwd,
        reason: Option<String>,
        network_approval_context: Option<NetworkApprovalContext>,
        proposed_execpolicy_amendment: Option<ExecPolicyAmendment>,
        additional_permissions: Option<AdditionalPermissionProfile>,
        available_decisions: Option<Vec<ReviewDecision>>,
    ) -> ReviewDecision
    where
        Cwd: Into<PathUri>,
    {
        let _elicitation = self.services.elicitations.register();
        //  command-level approvals use `call_id`.
        // `approval_id` is only present for subcommand callbacks (execve intercept)
        let effective_approval_id = approval_id.clone().unwrap_or_else(|| call_id.clone());
        let proposed_network_policy_amendments = network_approval_context.as_ref().map(|context| {
            vec![
                NetworkPolicyAmendment {
                    host: context.host.clone(),
                    action: NetworkPolicyRuleAction::Allow,
                },
                NetworkPolicyAmendment {
                    host: context.host.clone(),
                    action: NetworkPolicyRuleAction::Deny,
                },
            ]
        });
        let available_decisions = available_decisions.unwrap_or_else(|| {
            ExecApprovalRequestEvent::default_available_decisions(
                network_approval_context.as_ref(),
                proposed_execpolicy_amendment.as_ref(),
                proposed_network_policy_amendments.as_deref(),
                additional_permissions.as_ref(),
            )
        });
        let cwd_uri = cwd.into();
        let parsed_cmd = crate::tools::events::parse_command_for_path_uri(&command, &cwd_uri);
        let cwd = cwd_uri
            .to_abs_path()
            .unwrap_or_else(|_| turn_context.cwd().clone());
        let event = ExecApprovalRequestEvent {
            call_id,
            approval_id,
            turn_id: turn_context.sub_id.clone(),
            environment_id,
            started_at_ms: now_unix_timestamp_ms(),
            command,
            cwd,
            cwd_uri: Some(cwd_uri),
            reason,
            network_approval_context,
            proposed_execpolicy_amendment,
            proposed_network_policy_amendments,
            additional_permissions,
            available_decisions: Some(available_decisions),
            parsed_cmd,
        };
        // Add the tx_approve callback to the map before sending the request.
        let cleanup = CancellationToken::new();
        let _cleanup_on_drop = cleanup.clone().drop_guard();
        let (tx_approve, rx_approve) = oneshot::channel();
        let (owner, turn_state, prev_entry) = {
            let active = self.active_turn.lock().await;
            let Some(owner) = interactive_approval_owner(active.as_ref(), &turn_context.sub_id) else {
                return ReviewDecision::Abort;
            };
            let Some(at) = active.as_ref() else {
                return ReviewDecision::Abort;
            };
            let mut ts = at.turn_state.lock().await;
            let pending = PendingApproval::Command {
                offered_decisions: event.effective_available_decisions(),
                sender: tx_approve,
            };
            let previous = ts.insert_pending_approval(effective_approval_id.clone(), pending);
            (owner, Arc::clone(&at.turn_state), previous)
        };
        let key = effective_approval_id.clone();
        self.terminal_tasks.spawn(async move {
            cleanup.cancelled().await;
            // A stale requester must preserve a replacement with a live receiver.
            turn_state.lock().await.remove_closed_pending_approval(&key);
        });
        if prev_entry.is_some() {
            warn!(target: "codex_core::session", "Overwriting existing pending approval for call_id: {effective_approval_id}");
        }
        drop(prev_entry);

        tokio::select! {
            biased;
            _ = owner.cancelled() => return ReviewDecision::Abort,
            () = self.send_event(turn_context, EventMsg::ExecApprovalRequest(event)) => {}
        }
        let _interactive_wait_guard = turn_context
            .turn_timing_state
            .begin_interactive_wait(InteractiveWaitKind::Approval);
        tokio::select! {
            biased;
            _ = owner.cancelled() => ReviewDecision::Abort,
            response = rx_approve => response.unwrap_or(ReviewDecision::Abort),
        }
    }

    #[expect(
        clippy::await_holding_invalid_type,
        reason = "active turn checks and turn state updates must remain atomic"
    )]
    pub async fn request_patch_approval(
        &self,
        turn_context: &TurnContext,
        call_id: String,
        changes: HashMap<PathBuf, FileChange>,
        reason: Option<String>,
        grant_root: Option<PathBuf>,
    ) -> ReviewDecision {
        let _elicitation = self.services.elicitations.register();
        // Add the tx_approve callback to the map before sending the request.
        let approval_id = call_id.clone();
        let cleanup = CancellationToken::new();
        let _cleanup_on_drop = cleanup.clone().drop_guard();
        let (tx_approve, rx_approve) = oneshot::channel();
        let (owner, turn_state, prev_entry) = {
            let active = self.active_turn.lock().await;
            let Some(owner) = interactive_approval_owner(active.as_ref(), &turn_context.sub_id) else {
                return ReviewDecision::Abort;
            };
            let Some(at) = active.as_ref() else {
                return ReviewDecision::Abort;
            };
            let mut ts = at.turn_state.lock().await;
            let previous =
                ts.insert_pending_approval(approval_id.clone(), PendingApproval::Patch(tx_approve));
            (owner, Arc::clone(&at.turn_state), previous)
        };
        let key = approval_id.clone();
        self.terminal_tasks.spawn(async move {
            cleanup.cancelled().await;
            // A stale requester must preserve a replacement with a live receiver.
            turn_state.lock().await.remove_closed_pending_approval(&key);
        });
        if prev_entry.is_some() {
            warn!(target: "codex_core::session", "Overwriting existing pending approval for call_id: {approval_id}");
        }
        drop(prev_entry);

        let event = EventMsg::ApplyPatchApprovalRequest(ApplyPatchApprovalRequestEvent {
            call_id,
            turn_id: turn_context.sub_id.clone(),
            started_at_ms: now_unix_timestamp_ms(),
            changes,
            reason,
            grant_root,
        });
        tokio::select! {
            biased;
            _ = owner.cancelled() => return ReviewDecision::Abort,
            () = self.send_event(turn_context, event) => {}
        }
        let _interactive_wait_guard = turn_context
            .turn_timing_state
            .begin_interactive_wait(InteractiveWaitKind::Approval);
        tokio::select! {
            biased;
            _ = owner.cancelled() => ReviewDecision::Abort,
            response = rx_approve => response.unwrap_or(ReviewDecision::Abort),
        }
    }

    #[expect(
        clippy::await_holding_invalid_type,
        reason = "active turn checks and turn state updates must remain atomic"
    )]
    pub(crate) async fn request_permissions_for_cwd(
        self: &Arc<Self>,
        turn_context: &Arc<TurnContext>,
        call_id: String,
        args: RequestPermissionsArgs,
        cwd: AbsolutePathBuf,
        cancellation_token: CancellationToken,
    ) -> Option<RequestPermissionsResponse> {
        // A dropped requester must make any late response inert, including while the
        // notification is waiting to acquire the grant storage lock.
        let cancellation_token = Arc::new(cancellation_token.child_token());
        let _cancel_on_drop = cancellation_token.as_ref().clone().drop_guard();
        match turn_context.as_ref().approval_policy.value() {
            AskForApproval::Never => {
                return Some(RequestPermissionsResponse {
                    permissions: RequestPermissionProfile::default(),
                    scope: PermissionGrantScope::Turn,
                });
            }
            AskForApproval::Granular(granular_config)
                if !granular_config.allows_request_permissions() =>
            {
                return Some(RequestPermissionsResponse {
                    permissions: RequestPermissionProfile::default(),
                    scope: PermissionGrantScope::Turn,
                });
            }
            AskForApproval::OnRequest
            | AskForApproval::UnlessTrusted
            | AskForApproval::Granular(_) => {}
        }

        // Bind the request to the workspace captured for this turn, not a
        // later thread cwd or a workspace still waiting for startup.
        let Some(environment) = turn_context.environments.primary() else {
            return Some(RequestPermissionsResponse {
                permissions: RequestPermissionProfile::default(),
                scope: PermissionGrantScope::Turn,
            });
        };
        let approval_scope_id = environment.environment.approval_scope_id().to_string();
        let requested_permissions = args.permissions;
        let _elicitation = self.services.elicitations.register();
        let (tx_response, rx_response) = oneshot::channel();
        let (owner, originating_turn_state, prev_entry) = {
            let active = self.active_turn.lock().await;
            let owner = interactive_approval_owner(active.as_ref(), &turn_context.sub_id)?;
            if cancellation_token.is_cancelled() {
                return None;
            }
            let at = active.as_ref()?;
            let mut ts = at.turn_state.lock().await;
            let previous = ts.insert_pending_request_permissions(
                call_id.clone(),
                PendingRequestPermissions {
                    tx_response,
                    cancellation_token: cancellation_token.clone(),
                    requested_permissions: requested_permissions.clone(),
                    cwd: cwd.clone(),
                    approval_scope_id: approval_scope_id.clone(),
                },
            );
            (owner, Arc::clone(&at.turn_state), previous)
        };
        if prev_entry.is_some() {
            warn!(target: "codex_core::session", "Overwriting existing pending request_permissions for call_id: {call_id}");
        }
        drop(prev_entry);
        {
            let call_id = call_id.clone();
            let cancellation_token = Arc::clone(&cancellation_token);
            // The DropGuard cancels this exact registration even if delivery
            // or the response wait is interrupted.
            self.terminal_tasks.spawn(async move {
                cancellation_token.cancelled().await;
                originating_turn_state
                    .lock()
                    .await
                    .remove_pending_request_permissions_if_same(&call_id, &cancellation_token);
            });
        }

        let event = EventMsg::RequestPermissions(RequestPermissionsEvent {
            call_id: call_id.clone(),
            turn_id: turn_context.sub_id.clone(),
            started_at_ms: now_unix_timestamp_ms(),
            reason: args.reason,
            permissions: requested_permissions,
            cwd: Some(cwd.clone()),
            cwd_uri: Some(PathUri::from_abs_path(&cwd)),
        });
        tokio::select! {
            biased;
            _ = owner.cancelled() => return None,
            _ = cancellation_token.cancelled() => return None,
            () = self.send_event(turn_context.as_ref(), event) => {}
        }
        let _interactive_wait_guard = turn_context
            .turn_timing_state
            .begin_interactive_wait(InteractiveWaitKind::Permission);
        tokio::select! {
            biased;
            _ = owner.cancelled() => None,
            _ = cancellation_token.cancelled() => None,
            response = rx_response => response.ok(),
        }
    }

    #[expect(
        clippy::await_holding_invalid_type,
        reason = "active turn checks and turn state updates must remain atomic"
    )]
    pub async fn notify_request_permissions_response(
        &self,
        call_id: &str,
        response: RequestPermissionsResponse,
    ) {
        let (entry, originating_turn_state) = {
            let mut active = self.active_turn.lock().await;
            match active.as_mut() {
                Some(at) => {
                    let mut ts = at.turn_state.lock().await;
                    let entry = ts.remove_pending_request_permissions(call_id);
                    let originating_turn_state = entry.as_ref().map(|_| Arc::clone(&at.turn_state));
                    (entry, originating_turn_state)
                }
                None => (None, None),
            }
        };
        match entry {
            Some(entry) => {
                if entry.cancellation_token.is_cancelled() {
                    return;
                }
                let response = Self::normalize_request_permissions_response(
                    entry.requested_permissions,
                    response,
                    &PathUri::from_abs_path(&entry.cwd),
                );
                if !self
                    .record_granted_request_permissions_for_turn(
                        &response,
                        &entry.approval_scope_id,
                        originating_turn_state.as_ref(),
                        &entry.cancellation_token,
                    )
                    .await
                {
                    return;
                }
                if entry.tx_response.send(response).is_err() {
                    warn!(target: "codex_core::session",
                        call_id,
                        "request permissions response arrived after its receiver closed"
                    );
                }
            }
            None => {
                warn!(target: "codex_core::session", "No pending request_permissions found for call_id: {call_id}");
            }
        }
    }

    fn normalize_request_permissions_response(
        requested_permissions: RequestPermissionProfile,
        response: RequestPermissionsResponse,
        cwd: &PathUri,
    ) -> RequestPermissionsResponse {
        if response.permissions.is_empty() {
            return response;
        }

        RequestPermissionsResponse {
            permissions: intersect_uri_permission_profiles(
                requested_permissions.into(),
                response.permissions.into(),
                cwd,
            )
            .into(),
            scope: response.scope,
        }
    }

    async fn record_granted_request_permissions_for_turn(
        &self,
        response: &RequestPermissionsResponse,
        approval_scope_id: &str,
        originating_turn_state: Option<&Arc<Mutex<crate::state::TurnState>>>,
        cancellation_token: &CancellationToken,
    ) -> bool {
        if cancellation_token.is_cancelled() {
            return false;
        }
        if response.permissions.is_empty() {
            return true;
        }
        match response.scope {
            PermissionGrantScope::Turn => {
                if let Some(turn_state) = originating_turn_state {
                    let mut ts = turn_state.lock().await;
                    if cancellation_token.is_cancelled() {
                        return false;
                    }
                    let permissions: UriAdditionalPermissionProfile =
                        response.permissions.clone().into();
                    ts.record_granted_permissions(approval_scope_id, permissions);
                }
            }
            PermissionGrantScope::Session => {
                let mut state = self.state.lock().await;
                if cancellation_token.is_cancelled() {
                    return false;
                }
                state.record_granted_permissions(
                    approval_scope_id,
                    response.permissions.clone().into(),
                );
            }
        }
        true
    }

    #[expect(
        clippy::await_holding_invalid_type,
        reason = "active turn reads must stay consistent with the matching turn state"
    )]
    pub(crate) async fn granted_turn_permissions(
        &self,
        approval_scope_id: &str,
    ) -> Option<UriAdditionalPermissionProfile> {
        let (local, root_turn) = {
            let active = self.active_turn.lock().await;
            let active = active.as_ref()?;
            let ts = active.turn_state.lock().await;
            (
                ts.granted_permissions(approval_scope_id),
                active
                    .task
                    .as_ref()
                    .map(|task| task.turn_context.validation_root_turn.clone()),
            )
        };
        let Some(root_turn) = root_turn else {
            return local;
        };
        // Release child locks before inspecting root. Never carry a turn grant
        // into a different root turn or promote it to a session grant.
        let Some(root) = self
            .services
            .agent_control
            .root_session_for_permissions(self.thread_id)
            .await
        else {
            return local;
        };
        if root.thread_id.to_string() != root_turn.0 {
            return local;
        }
        let inherited = {
            let active = root.active_turn.lock().await;
            let Some(active) = active.as_ref() else {
                return local;
            };
            if active.task.as_ref().is_none_or(|task| {
                task.turn_context.sub_id != root_turn.1
                    || task.turn_context.validation_root_turn != root_turn
            }) {
                return local;
            }
            let ts = active.turn_state.lock().await;
            ts.granted_permissions(approval_scope_id)
        };
        merge_uri_permission_profiles(local.as_ref(), inherited.as_ref())
    }

    pub(crate) async fn granted_session_permissions(
        &self,
        approval_scope_id: &str,
    ) -> Option<UriAdditionalPermissionProfile> {
        let local = {
            let state = self.state.lock().await;
            state.granted_permissions(approval_scope_id)
        };
        let Some(root) = self
            .services
            .agent_control
            .root_session_for_permissions(self.thread_id)
            .await
        else {
            return local;
        };
        let inherited = {
            let state = root.state.lock().await;
            state.granted_permissions(approval_scope_id)
        };
        merge_uri_permission_profiles(local.as_ref(), inherited.as_ref())
    }

    #[expect(
        clippy::await_holding_invalid_type,
        reason = "active turn checks and turn state updates must remain atomic"
    )]
    pub async fn notify_approval(&self, approval_id: &str, decision: ReviewDecision) {
        let entry = {
            let mut active = self.active_turn.lock().await;
            match active.as_mut() {
                Some(at) => {
                    let mut ts = at.turn_state.lock().await;
                    ts.remove_pending_approval(approval_id)
                }
                None => None,
            }
        };
        match entry {
            Some(pending) => {
                let (tx_approve, decision) = pending.admit_decision(approval_id, decision);
                if tx_approve.send(decision).is_err() {
                    warn!(target: "codex_core::session", approval_id, "approval arrived after its receiver closed");
                }
            }
            None => {
                warn!(target: "codex_core::session", "No pending approval found for call_id: {approval_id}");
            }
        }
    }

    #[expect(
        clippy::await_holding_invalid_type,
        reason = "approval ownership and its originating turn are captured atomically"
    )]
    pub(crate) async fn take_pending_approval(
        &self,
        approval_id: &str,
        expected_turn_id: Option<&str>,
        matches_approval: impl FnOnce(&PendingApproval) -> bool,
    ) -> Option<(String, PendingApproval)> {
        let mut active = self.active_turn.lock().await;
        let active = active.as_mut()?;
        let turn_id = active.terminal.as_ref()?.turn_id().to_owned();
        if expected_turn_id.is_some_and(|expected| expected != turn_id) {
            return None;
        }
        let pending = active
            .turn_state
            .lock()
            .await
            .remove_pending_approval_if(approval_id, matches_approval)?;
        (!pending.is_closed()).then_some((turn_id, pending))
    }
}
