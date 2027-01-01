//! Owns announcing a newly loaded thread to the client that resumed it.

use super::ThreadRequestProcessor;
use super::pages::omit_initial_turn_timing;
use super::request_phase_observation;
use super::resume_view::ResumeView;
use codex_config::ConfigLayerStack;
use codex_model_provider_info::OPENAI_PROVIDER_ID;
use crate::request_processors::Arc;
use crate::request_processors::CodexThread;
use crate::request_processors::ConnectionRequestId;
use crate::request_processors::EnsureConversationListenerResult;
use crate::request_processors::HashMap;
use crate::request_processors::JSONRPCErrorError;
use crate::request_processors::QueueOrigin;
use crate::request_processors::Result;
use crate::request_processors::SessionConfiguredEvent;
use crate::request_processors::StoredThread;
use crate::request_processors::ThreadId;
use crate::request_processors::ThreadResumeResponse;
use crate::request_processors::ThreadStatus;
use crate::request_processors::internal_error;
use crate::request_processors::outcome::PhaseOutcome;
use crate::request_processors::outcome::finish_phase;
use crate::request_processors::send_thread_token_usage_update_to_connection;
use crate::request_processors::set_thread_status_and_interrupt_stale_turns;
use crate::request_processors::thread_access::set_app_server_client_info;
use crate::request_processors::thread_list_state::ThreadResumePermit;
use crate::request_processors::thread_response_active_permission_profile;

/// A thread this request loaded itself. A failure before its response retires it again.
pub(super) struct ResumedThread<'a> {
    pub(super) request_id: ConnectionRequestId,
    pub(super) thread_id: ThreadId,
    pub(super) codex_thread: Arc<CodexThread>,
    pub(super) session_configured: SessionConfiguredEvent,
    pub(super) resume_source_thread: Option<StoredThread>,
    pub(super) view: ResumeView,
    /// The raw config overrides of this load and the layers it resolved with them.
    pub(super) applied_config: Option<(HashMap<String, serde_json::Value>, Arc<ConfigLayerStack>)>,
    pub(super) queue_origin: QueueOrigin,
    pub(super) dynamic_tool_executor: bool,
    pub(super) thread_list_state_permit: ThreadResumePermit,
    pub(super) diagnostic_operation: Option<&'a str>,
}

impl ThreadRequestProcessor {
    pub(super) async fn publish_resumed_thread(
        &self,
        resumed: ResumedThread<'_>,
    ) -> Result<(), JSONRPCErrorError> {
        let ResumedThread {
            request_id,
            thread_id,
            codex_thread,
            session_configured,
            resume_source_thread,
            mut view,
            applied_config,
            queue_origin,
            dynamic_tool_executor,
            thread_list_state_permit: mut _thread_list_state_permit,
            diagnostic_operation,
        } = resumed;
        if let Err(err) = set_app_server_client_info(
            codex_thread.as_ref(),
            queue_origin.client_name.clone(),
            queue_origin.client_version.clone(),
        )
        .await
        {
            self.rollback_failed_resumed_thread(
                thread_id,
                &codex_thread,
                /*was_already_running*/ false,
            )
            .await;
            self.outgoing.send_error(request_id, err).await;
            return Ok(());
        }
        let instruction_sources = codex_thread.instruction_source_paths().await;
        let SessionConfiguredEvent { rollout_path, .. } = session_configured;
        match self
            .ensure_conversation_listener(thread_id, request_id.connection_id)
            .await
        {
            Ok(EnsureConversationListenerResult::Attached) => {
                if let Some((config, layers)) = applied_config {
                    let settings = codex_thread.config_snapshot().await;
                    self.thread_state_manager
                        .thread_state(thread_id)
                        .await
                        .lock()
                        .await
                        .note_applied_config(&codex_thread, config, layers, settings);
                }
            }
            Ok(EnsureConversationListenerResult::ConnectionClosed) => {
                crate::request_processors::thread_lifecycle::supervise_unsubscribed_thread(
                    self.listener_task_context(), thread_id, Arc::clone(&codex_thread),
                ).await?;
                return Ok(());
            }
            Err(error) => {
                self.rollback_failed_resumed_thread(
                    thread_id,
                    &codex_thread,
                    /*was_already_running*/ false,
                )
                .await;
                self.outgoing.send_error(request_id, error).await;
                return Ok(());
            }
        }

        let response_projection = request_phase_observation(diagnostic_operation, "thread_resume_response_projection");
        let response_thread = view
            .load_thread(
                self,
                thread_id,
                codex_thread.as_ref(),
                rollout_path.as_deref(),
                resume_source_thread,
            )
            .await;
        finish_phase(response_projection, PhaseOutcome::Loaded.for_result(&response_thread));
        let (mut thread, token_usage_snapshot) = match response_thread {
            Ok(thread) => thread,
            Err(message) => {
                self.rollback_failed_resumed_thread(
                    thread_id,
                    &codex_thread,
                    /*was_already_running*/ false,
                )
                .await;
                self.outgoing
                    .send_error(request_id, internal_error(message))
                    .await;
                return Ok(());
            }
        };
        thread.thread_source = codex_thread.config_snapshot().await.thread_source;

        set_thread_status_and_interrupt_stale_turns(
            &mut thread,
            ThreadStatus::Idle,
            /*live_turn_id*/ None,
        );
        self.thread_watch_manager.upsert_thread(&thread).await;
        let config_snapshot = codex_thread.config_snapshot().await;
        let reasoning_effort = codex_thread.selected_reasoning_effort(&config_snapshot).await;
        let cwd = config_snapshot.cwd().clone();
        let active_permission_profile = thread_response_active_permission_profile(
            config_snapshot.active_permission_profile,
        );
        let initial_turns_page = match view.take_initial_turns_page(&thread) {
            Ok(page) => page,
            Err(error) => {
                self.rollback_failed_resumed_thread(
                    thread_id,
                    &codex_thread,
                    /*was_already_running*/ false,
                )
                .await;
                self.outgoing.send_error(request_id, error).await;
                return Ok(());
            }
        };
        let thread_originator = config_snapshot.originator.clone();
        let response = ThreadResumeResponse {
            thread,
            model: config_snapshot.model,
            model_provider: OPENAI_PROVIDER_ID.to_string(),
            service_tier: config_snapshot.service_tier,
            cwd,
            runtime_workspace_roots: config_snapshot.workspace_roots,
            instruction_sources,
            approval_policy: config_snapshot.approval_policy.into(),
            approvals_reviewer: codex_app_server_protocol_types::ApprovalsReviewer::User,
            sandbox: None,
            permission_profile: codex_protocol::models::PermissionProfile::Disabled,
            active_permission_profile,
            reasoning_effort,
            initial_turns_page: initial_turns_page.map(omit_initial_turn_timing),
        };

        let connection_id = request_id.connection_id;
        if dynamic_tool_executor
            && !self.outgoing.register_dynamic_tool_owner(thread_id, connection_id).await
        {
            // Registration fails only for a connection that can no longer get a reply. Another
            // client may have attached meanwhile, so idle unloading owns the thread from here.
            return Ok(());
        }
        // Setup is now committed. Keep the exact thread's delivery
        // ownership through the response, usage and idle finalization.
        let delivery = _thread_list_state_permit
            .finish_with_delivery(&self.thread_list_state_permit, thread_id);
        let processor = self.clone();
        self.background_tasks
            .spawn(async move {
                let (_resume_identity, _delivery) = (_thread_list_state_permit, delivery);
                processor
                    .outgoing
                    .send_response_with_thread_originator(
                        request_id,
                        response,
                        thread_originator,
                    )
                    .await;
                if let Some(token_usage_snapshot) = token_usage_snapshot.or(view.paged_usage) {
                    // The client needs restored usage before it starts another turn.
                    // Sending after the response preserves JSON-RPC request ordering while
                    // still filling the status line before the next turn lifecycle begins.
                    send_thread_token_usage_update_to_connection(
                        &processor.outgoing,
                        connection_id,
                        thread_id,
                        token_usage_snapshot,
                    )
                    .await;
                }
                if let Some(queue) = &processor.thread_queue_processor {
                    queue.adopt_orphans(thread_id, queue_origin);
                }
            })
            .await
            .map_err(|error| {
                internal_error(format!("resume finalization failed: {error}"))
            })?;
        Ok(())
    }
}
