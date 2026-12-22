use super::ParsedThreadId;
use super::ThreadRequestProcessor;
use super::core_thread_write_error;
use super::persisted_settings::persisted_permission_profile_for_config;
use super::persisted_settings::persisted_settings_fallback;
use super::persisted_settings::persisted_settings_override_mask;
use super::persisted_settings::seed_persisted_approval_policy;
use super::projection::set_thread_name_from_title;
use super::should_finalize_failed_thread_setup;
use super::verify_prepared_thread_identity;
use codex_model_provider_info::OPENAI_PROVIDER_ID;
use codex_protocol::persisted_thread_settings::reduce_persisted_thread_settings;
use crate::request_processors::AbsolutePathBuf;
use crate::request_processors::Arc;
use crate::request_processors::CodexErr;
use crate::request_processors::ConnectionRequestId;
use crate::request_processors::EnsureConversationListenerResult;
use crate::request_processors::ForkSnapshot;
use crate::request_processors::InitialHistory;
use crate::request_processors::JSONRPCErrorError;
use crate::request_processors::NewThread;
use crate::request_processors::Result;
use crate::request_processors::ResumedHistory;
use crate::request_processors::RolloutItem;
use crate::request_processors::ServerNotification;
use crate::request_processors::StoreThreadMetadataPatch;
use crate::request_processors::ThreadForkParams;
use crate::request_processors::ThreadForkResponse;
use crate::request_processors::ThreadId;
use crate::request_processors::ThreadStore;
use crate::request_processors::config_errors::ConfigLoadResultExt;
use crate::request_processors::internal_error;
use crate::request_processors::invalid_request;
use crate::request_processors::resolve_runtime_workspace_roots;
use crate::request_processors::resolve_thread_status;
use crate::request_processors::send_thread_token_usage_update_to_connection;
use crate::request_processors::thread_access::set_app_server_client_info;
use crate::request_processors::thread_response_active_permission_profile;
use crate::request_processors::thread_started_notification;
use crate::request_processors::truncate_rollout_after_turn_id;
use crate::request_processors::warn;

impl ThreadRequestProcessor {
    pub(crate) async fn thread_fork(
        &self,
        request_id: ConnectionRequestId,
        params: ThreadForkParams,
        app_server_client_name: Option<String>,
        app_server_client_version: Option<String>,
        supports_openai_form_elicitation: bool,
        prepared_thread_id: Option<ThreadId>,
    ) -> Result<(), JSONRPCErrorError> {
        let ThreadForkParams {
            thread_id,
            last_turn_id,
            path,
            model,
            service_tier,
            cwd,
            runtime_workspace_roots,
            approval_policy,
            permissions,
            config: cli_overrides,
            base_instructions,
            developer_instructions,
            thread_source,
            exclude_turns,
        } = params;
        let include_turns = !exclude_turns;
        let parsed_thread_id = ParsedThreadId::parse(&thread_id);
        let mut source_thread = self
            .read_stored_thread_for_resume(
                &parsed_thread_id,
                path.as_ref(),
                /*include_history*/ true,
            )
            .await?;
        let source_thread_id = source_thread.thread_id;
        verify_prepared_thread_identity(prepared_thread_id, source_thread_id)?;
        let use_head_metadata_fallback = last_turn_id.is_none();
        let source_thread_name = source_thread
            .name
            .as_deref()
            .and_then(codex_thread_store::normalize_thread_name);
        let mut source_history = source_thread
            .history
            .take()
            .ok_or_else(|| {
                internal_error(format!(
                    "thread {source_thread_id} did not include persisted history"
                ))
            })?;
        if let Some(last_turn_id) = last_turn_id.as_deref() {
            source_history.items = truncate_rollout_after_turn_id(&source_history.items, last_turn_id)
                .map_err(|err| core_thread_write_error("truncate thread for fork", err))?;
            // Selection preserves a prefix and only appends synthetic response
            // notices. No diagnostic can move into a discarded index.
            source_history.diagnostic_origins.retain(|index, _| {
                source_history.items.get(*index).is_some_and(RolloutItem::is_origin_diagnostic)
            });
        }
        let history_items = Arc::new(source_history.items);
        // Fork has no initial page parameter. Use the selected source prefix
        // before core takes ownership, without rereading the fork's rollout.
        let inherited_usage = if exclude_turns {
            let items = Arc::clone(&history_items);
            tokio::task::spawn_blocking(move || {
                crate::request_processors::token_usage_replay::snapshot_without_turns(&items)
            })
            .await
            .map_err(|error| internal_error(format!("fork usage projection failed: {error}")))?
        } else {
            None
        };
        let persisted_fallback = if use_head_metadata_fallback {
            persisted_settings_fallback(&source_thread)
        } else {
            Default::default()
        };
        let reduced_settings =
            reduce_persisted_thread_settings(&history_items, persisted_fallback.clone());
        let history_cwd = reduced_settings
            .cwd
            .as_ref()
            .map(AbsolutePathBuf::to_path_buf)
            .or_else(|| use_head_metadata_fallback.then(|| source_thread.cwd.clone()));

        let request_overrides = cli_overrides;
        let runtime_workspace_roots = runtime_workspace_roots.map(resolve_runtime_workspace_roots);
        let mut typesafe_overrides = self.build_thread_config_overrides(
            model,
            service_tier,
            cwd,
            runtime_workspace_roots,
            approval_policy,
            permissions,
            base_instructions,
            developer_instructions,
            /*personality*/ None,
        );
        let explicit_overrides = persisted_settings_override_mask(
            request_overrides.as_ref(),
            &typesafe_overrides,
            &self.config_manager.current_cli_overrides(),
        );
        seed_persisted_approval_policy(
            &mut typesafe_overrides,
            &reduced_settings,
            &explicit_overrides,
        );
        // Derive a Config using the same logic as new conversation, honoring overrides if provided.
        let policy_generation = self.config_manager.policy_generation();
        let config = self
            .config_manager
            .load_for_cwd_with_persisted_permissions(
                request_overrides,
                typesafe_overrides,
                history_cwd,
                persisted_permission_profile_for_config(&reduced_settings, &explicit_overrides),
            )
            .await
            .map_config_load_error()?;

        // Preparation can overlap unrelated mutations. Revalidate the source
        // and inherited project under publication admission before activation.
        let project_permit = if let Some(id) = source_thread.project_id.as_ref() {
            let permit = self.thread_list_state_permit.acquire_publication().await;
            let current = self
                .read_stored_thread_for_resume(&parsed_thread_id, path.as_ref(), false)
                .await?;
            if current.thread_id != source_thread_id
                || current.rollout_path != source_thread.rollout_path
                || current.archived_at != source_thread.archived_at
                || current.project_id.as_ref() != Some(id)
            {
                return Err(invalid_request(
                    "fork source changed during preparation; retry the request",
                ));
            }
            if self
                .thread_store
                .read_project(id.clone())
                .await
                .map_err(|error| internal_error(error.to_string()))?
                .is_none()
            {
                return Err(invalid_request(format!("project not found: {id}")));
            }
            Some(permit)
        } else {
            None
        };

        self.config_manager
            .validate_policy_generation(policy_generation)
            .map_config_load_error()?;

        let NewThread {
            thread_id,
            thread: forked_thread,
            session_configured,
            ..
        } = crate::bespoke_event_handling::with_startup_mcp_elicitation(
            Arc::clone(&self.outgoing),
            request_id.connection_id,
            self.thread_manager.fork_thread_from_history_with_settings(
                ForkSnapshot::Interrupted,
                config,
                InitialHistory::Resumed(ResumedHistory {
                    conversation_id: source_thread_id,
                    history: history_items,
                    rollout_path: source_thread.rollout_path.clone(),
                    diagnostic_origins: source_history.diagnostic_origins,
                }),
                thread_source,
                self.outgoing.request_trace_context(&request_id).await,
                supports_openai_form_elicitation,
                codex_core::ThreadSettingsReconstruction {
                    fallback: persisted_fallback,
                    explicit_overrides,
                    precomputed: Some(reduced_settings),
                },
            ),
        )
        .await
        .map_err(|err| match err {
            CodexErr::Io(_) | CodexErr::Json(_) => {
                invalid_request(format!("failed to load thread {source_thread_id}: {err}"))
            }
            CodexErr::InvalidRequest(message) => invalid_request(message),
            err => internal_error(format!("error forking thread: {err}")),
        })?;

        if let Err(error) = self
            .config_manager
            .validate_policy_generation(policy_generation)
            .map_config_load_error()
        {
            if !self
                .thread_manager
                .rollback_thread_spawn(thread_id, &forked_thread)
                .await
            {
                return Err(internal_error(format!(
                    "{message}; failed to roll back forked thread {thread_id}; admission was not retried",
                    message = error.message,
                )));
            }
            self.finalize_thread_teardown(thread_id).await;
            return Err(error);
        }
        let fork_setup_result = async {
            set_app_server_client_info(
                forked_thread.as_ref(),
                app_server_client_name,
                app_server_client_version,
            )
            .await?;
            if source_thread.project_id.is_some() || source_thread_name.is_some() {
                self.thread_manager
                    .update_thread_metadata(
                        thread_id,
                        StoreThreadMetadataPatch {
                            project_id: source_thread.project_id.clone().map(Some),
                            name: source_thread_name.clone().map(Some),
                            ..Default::default()
                        },
                        /*include_archived*/ true,
                    )
                    .await
                    .map_err(|err| core_thread_write_error("inherit source thread metadata", err))?;
            }

            let instruction_sources = forked_thread.legacy_instruction_sources().await;

            // Core materializes the forked rollout before returning it.
            let stored_thread = self
                .read_stored_thread_for_new_fork(thread_id, include_turns)
                .await?;
            let (thread, token_usage_snapshot) = if include_turns {
                let processor = self.clone();
                tokio::task::spawn_blocking(move || {
                    processor.stored_thread_to_api_thread_with_token_usage(
                        stored_thread,
                        true,
                    )
                })
                .await
                .map_err(|error| internal_error(format!("fork history projection failed: {error}")))?
            } else {
                self.stored_thread_to_api_thread_with_token_usage(
                    stored_thread,
                    false,
                )
            };
            Ok::<_, JSONRPCErrorError>((instruction_sources, thread, token_usage_snapshot))
        }
        .await;
        let (instruction_sources, mut thread, token_usage_snapshot) =
            match fork_setup_result {
                Ok(result) => result,
                Err(err) => {
                    let rollback_succeeded = self
                        .thread_manager
                        .rollback_thread_spawn(thread_id, &forked_thread)
                        .await;
                    let thread_id_still_loaded = !rollback_succeeded
                        && self.thread_manager.get_thread(thread_id).await.is_ok();
                    if should_finalize_failed_thread_setup(
                        rollback_succeeded,
                        thread_id_still_loaded,
                    ) {
                        self.finalize_thread_teardown(thread_id).await;
                    } else {
                        warn!(target: "codex_app_server_handlers::request_processors::thread_processor",
                            "skipping app-server cleanup for failed fork {thread_id}: \
                         a different thread instance is loaded under that id"
                        );
                    }
                    return Err(err);
                }
            };
        let config_snapshot = forked_thread.config_snapshot().await;
        if let Some(name) = source_thread_name {
            set_thread_name_from_title(&mut thread, name);
        }
        thread.session_id = session_configured.session_id.to_string();
        thread.thread_source = config_snapshot.thread_source.clone();

        match self
            .ensure_conversation_listener(thread_id, request_id.connection_id, false)
            .await
        {
            Ok(EnsureConversationListenerResult::Attached) => {}
            Ok(EnsureConversationListenerResult::ConnectionClosed) => {
                crate::request_processors::thread_lifecycle::supervise_unsubscribed_thread(
                    self.listener_task_context(), thread_id, Arc::clone(&forked_thread),
                ).await?;
                return Err(invalid_request(
                    "thread/fork connection closed during setup",
                ));
            }
            Err(error) => {
                let rolled_back = self
                    .thread_manager
                    .rollback_thread_spawn(thread_id, &forked_thread)
                    .await;
                let still_loaded =
                    !rolled_back && self.thread_manager.get_thread(thread_id).await.is_ok();
                if should_finalize_failed_thread_setup(rolled_back, still_loaded) {
                    self.finalize_thread_teardown(thread_id).await;
                }
                return Err(error);
            }
        }

        self.thread_watch_manager
            .upsert_thread_silently(&thread)
            .await;

        thread.status = resolve_thread_status(
            self.thread_watch_manager
                .loaded_status_for_thread(&thread.id)
                .await,
            /*has_in_progress_turn*/ false,
        );
        let active_permission_profile =
            thread_response_active_permission_profile(config_snapshot.active_permission_profile);
        let permission_profile = config_snapshot.permission_profile.clone();
        let thread_originator = config_snapshot.originator.clone();

        let notif = thread_started_notification(&mut thread);
        let response = ThreadForkResponse {
            thread,
            model: session_configured.model,
            model_provider: OPENAI_PROVIDER_ID.to_string(),
            service_tier: session_configured.service_tier,
            cwd: session_configured.cwd,
            runtime_workspace_roots: config_snapshot.workspace_roots,
            instruction_sources,
            approval_policy: session_configured.approval_policy.into(),
            approvals_reviewer: codex_app_server_protocol_types::ApprovalsReviewer::User,
            sandbox: None,
            permission_profile,
            active_permission_profile,
            reasoning_effort: session_configured.reasoning_effort,
        };

        // A project-bearing fork publishes both from its source and under its
        // new ID. The delivery handoff must exclude mutations of either thread.
        let _publication_delivery = project_permit.map(|permit| {
            self.thread_list_state_permit.publication_delivery(
                permit,
                thread_id,
                Some(source_thread_id),
            )
        });
        let connection_id = request_id.connection_id;
        self.outgoing
            .send_response_with_thread_originator(request_id, response, thread_originator)
            .await;
        if let Some(mut token_usage_snapshot) = token_usage_snapshot.or(inherited_usage) {
            // Preserve the inherited context estimate without charging the
            // source thread's historical usage to the fork.
            token_usage_snapshot.info = token_usage_snapshot.info.for_fork();
            // Mirror the resume contract for forks: the new thread is usable as soon
            // as the response arrives, so restored usage must follow immediately.
            send_thread_token_usage_update_to_connection(
                &self.outgoing,
                connection_id,
                thread_id,
                token_usage_snapshot,
            )
            .await;
        }

        self.outgoing
            .send_server_notification(ServerNotification::ThreadStarted(notif))
            .await;
        Ok(())
    }
}
