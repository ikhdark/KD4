use super::InitializedClientMetadata;
use super::MessageProcessor;
use codex_app_server_protocol_types::ClientRequest;
use codex_app_server_protocol_types::ClientResponsePayload;
use codex_app_server_protocol_types::JSONRPCErrorError;
use codex_app_server_protocol_types::TurnStartCancelResponse;
use codex_app_server_protocol_types::TurnStartCancelStatus;
use crate::error_code::internal_error;
use crate::outgoing_message::ConnectionRequestId;
use crate::outgoing_message::RequestContext;
use crate::request_processors::QueueOrigin;
use crate::request_processors::git_diff_to_remote_response;
use crate::thread_state::DirectTurnStartCancellation;
use std::sync::Arc;

impl MessageProcessor {
    // Keep handler state out of the cancellation/select wrapper's stack frame.
    // The request still runs lazily in the same task, under its existing panic boundary.
    pub(super) fn handle_initialized_client_request(
        self: Arc<Self>,
        connection_request_id: ConnectionRequestId,
        codex_request: ClientRequest,
        request_context: RequestContext,
        client_metadata: InitializedClientMetadata,
    ) -> std::pin::Pin<Box<impl std::future::Future<Output = Result<(), JSONRPCErrorError>> + Send>>
    {
        Box::pin(async move {
            let InitializedClientMetadata {
                app_server_client_name,
                client_version,
                supports_openai_form_elicitation,
                rpc_gate,
                turn_start_cancellation,
                direct_turn_start,
                direct_turn_start_cancel,
                mobile_observation_id,
                prepared_thread_id,
            } = client_metadata;
            let connection_id = connection_request_id.connection_id;
            let request_id = ConnectionRequestId {
                connection_id,
                request_id: codex_request.id().clone(),
            };
            let observation = mobile_observation_id.as_deref().map(|operation| {
                codex_protocol::timing::observations::Span::start(
                    if operation.starts_with("local:") { "local_rpc_handler" } else { "mobile_rpc_handler" }, "", "", operation,
                    serde_json::json!({"method":codex_request.method_name(),
                        "connection_id":connection_id.0, "boundary":"initialized_handler"}),
                )
            });

            let result: Result<Option<ClientResponsePayload>, JSONRPCErrorError> =
                match codex_request {
                    ClientRequest::Initialize { .. } => {
                        panic!("Initialize should be handled before initialized request dispatch");
                    }
                    ClientRequest::ConfigRead { params, .. } => self
                        .config_processor
                        .read(params)
                        .await
                        .map(|response| Some(response.into())),
                    ClientRequest::ConfigValueWrite { params, .. } => {
                        self.config_processor.value_write(params).await.map(Some)
                    }
                    ClientRequest::ConfigBatchWrite { params, .. } => {
                        self.config_processor.batch_write(params).await.map(Some)
                    }
                    ClientRequest::ExperimentalFeatureEnablementSet { params, .. } => {
                        self.config_processor
                            .experimental_feature_enablement_set(request_id.clone(), params)
                            .await
                    }
                    ClientRequest::RemoteControlEnable { params, .. } => self
                        .remote_control_processor
                        .enable(
                            params.is_some_and(|params| params.ephemeral),
                            app_server_client_name.as_deref(),
                        )
                        .await
                        .map(|response| Some(response.into())),
                    ClientRequest::RemoteControlDisable { params, .. } => self
                        .remote_control_processor
                        .disable(
                            params.is_some_and(|params| params.ephemeral),
                            app_server_client_name.as_deref(),
                            &request_id.request_id.to_string(),
                        )
                        .await
                        .map(|response| Some(response.into())),
                    ClientRequest::RemoteControlStatusRead { .. } => self
                        .remote_control_processor
                        .status_read()
                        .map(|response| Some(response.into())),
                    ClientRequest::RemoteControlPairingStart { params, .. } => self
                        .remote_control_processor
                        .pairing_start(params, app_server_client_name.as_deref())
                        .await
                        .map(|response| Some(response.into())),
                    ClientRequest::RemoteControlPairingStatus { params, .. } => self
                        .remote_control_processor
                        .pairing_status(params)
                        .await
                        .map(|response| Some(response.into())),
                    ClientRequest::RemoteControlClientsList { params, .. } => self
                        .remote_control_processor
                        .clients_list(params)
                        .await
                        .map(|response| Some(response.into())),
                    ClientRequest::RemoteControlClientsRevoke { params, .. } => self
                        .remote_control_processor
                        .clients_revoke(params)
                        .await
                        .map(|response| Some(response.into())),
                    ClientRequest::ConfigRequirementsRead { .. } => self
                        .config_processor
                        .config_requirements_read()
                        .await
                        .map(|response| Some(response.into())),
                    ClientRequest::FsReadFile { params, .. } => self
                        .fs_processor
                        .read_file(params, mobile_observation_id.as_deref())
                        .await
                        .map(|response| Some(response.into())),
                    ClientRequest::FsReadFileRange { params, .. } => self
                        .fs_processor
                        .read_file_range(params, mobile_observation_id.as_deref())
                        .await
                        .map(|response| Some(response.into())),
                    ClientRequest::FsWriteFile { params, .. } => self
                        .fs_processor
                        .write_file(params)
                        .await
                        .map(|response| Some(response.into())),
                    ClientRequest::FsCreateDirectory { params, .. } => self
                        .fs_processor
                        .create_directory(params)
                        .await
                        .map(|response| Some(response.into())),
                    ClientRequest::FsGetMetadata { params, .. } => self
                        .fs_processor
                        .get_metadata(params, mobile_observation_id.as_deref())
                        .await
                        .map(|response| Some(response.into())),
                    ClientRequest::FsReadDirectory { params, .. } => self
                        .fs_processor
                        .read_directory(params, mobile_observation_id.as_deref())
                        .await
                        .map(|response| Some(response.into())),
                    ClientRequest::FsRemove { params, .. } => self
                        .fs_processor
                        .remove(params)
                        .await
                        .map(|response| Some(response.into())),
                    ClientRequest::FsCopy { params, .. } => self
                        .fs_processor
                        .copy(params)
                        .await
                        .map(|response| Some(response.into())),
                    ClientRequest::FsWatch { params, .. } => self
                        .fs_processor
                        .watch(connection_id, params, &rpc_gate)
                        .await
                        .map(|response| Some(response.into())),
                    ClientRequest::FsUnwatch { params, .. } => self
                        .fs_processor
                        .unwatch(connection_id, params)
                        .await
                        .map(|response| Some(response.into())),
                    // Keep lifecycle-handler state out of the shared RPC poll frame.
                    ClientRequest::ThreadStart { params, .. } => {
                        Box::pin(self.thread_processor.thread_start(
                            request_id.clone(),
                            params,
                            app_server_client_name.clone(),
                            client_version.clone(),
                            supports_openai_form_elicitation,
                            request_context,
                        ))
                        .await
                        .map(|()| None)
                    }
                    ClientRequest::ThreadUnsubscribe { params, .. } => self
                        .thread_processor
                        .thread_unsubscribe(params, request_id.connection_id)
                        .await
                        .map(|response| Some(response.into())),
                    ClientRequest::ThreadResume { params, .. } => {
                        Box::pin(self.thread_processor.thread_resume(
                            request_id.clone(),
                            params,
                            (app_server_client_name.clone(), client_version.clone()),
                            /*supports_openai_form_elicitation*/
                            supports_openai_form_elicitation,
                            mobile_observation_id.as_deref(),
                            prepared_thread_id,
                        ))
                        .await
                        .map(|()| None)
                    }
                    ClientRequest::ThreadFork { params, .. } => {
                        Box::pin(self.thread_processor.thread_fork(
                            request_id.clone(),
                            params,
                            app_server_client_name.clone(),
                            client_version.clone(),
                            /*supports_openai_form_elicitation*/
                            supports_openai_form_elicitation,
                            prepared_thread_id,
                        ))
                        .await
                        .map(|()| None)
                    }
                    ClientRequest::ThreadArchive { params, .. } => {
                        self.thread_processor
                            .thread_archive(request_id.clone(), params)
                            .await
                    }
                    ClientRequest::ThreadDelete { params, .. } => {
                        self.thread_processor
                            .thread_delete(request_id.clone(), params)
                            .await
                    }
                    ClientRequest::ThreadIncrementElicitation { params, .. } => self
                        .thread_processor
                        .thread_increment_elicitation(&request_id, params)
                        .await
                        .map(|response| Some(response.into())),
                    ClientRequest::ThreadDecrementElicitation { params, .. } => self
                        .thread_processor
                        .thread_decrement_elicitation(&request_id, params)
                        .await
                        .map(|response| Some(response.into())),
                    ClientRequest::ThreadSetName { params, .. } => {
                        self.thread_processor
                            .thread_set_name(request_id.clone(), params)
                            .await
                    }
                    ClientRequest::ThreadMetadataUpdate { params, .. } => self
                        .thread_processor
                        .thread_metadata_update(params)
                        .await
                        .map(|response| Some(response.into())),
                    ClientRequest::ThreadSettingsUpdate { params, .. } => self
                        .turn_processor
                        .thread_settings_update(&request_id, params)
                        .await
                        .map(|response| Some(response.into())),
                    ClientRequest::ThreadUnarchive { params, .. } => {
                        self.thread_processor
                            .thread_unarchive(request_id.clone(), params)
                            .await
                    }
                    ClientRequest::ThreadCompactStart { params, .. } => self
                        .thread_processor
                        .thread_compact_start(&request_id, params)
                        .await
                        .map(|response| Some(response.into())),
                    ClientRequest::ThreadBackgroundTerminalsClean { params, .. } => self
                        .thread_processor
                        .thread_background_terminals_clean(&request_id, params)
                        .await
                        .map(|response| Some(response.into())),
                    ClientRequest::ThreadBackgroundTerminalsList { params, .. } => self
                        .thread_processor
                        .thread_background_terminals_list(params)
                        .await
                        .map(|response| Some(response.into())),
                    ClientRequest::ThreadBackgroundTerminalsTerminate { params, .. } => self
                        .thread_processor
                        .thread_background_terminals_terminate(params)
                        .await
                        .map(|response| Some(response.into())),
                    ClientRequest::ThreadRollback { params, .. } => {
                        self.thread_processor
                            .thread_rollback(&request_id, params, app_server_client_name.as_deref())
                            .await
                    }
                    ClientRequest::ThreadQueueList { params, .. } => self
                        .thread_queue_processor
                        .list(params)
                        .await
                        .map(|response| Some(response.into())),
                    ClientRequest::ThreadQueueAdd { params, .. } => self
                        .thread_queue_processor
                        .add(
                            params,
                            QueueOrigin {
                                request_id: request_id.clone(),
                                client_name: app_server_client_name.clone(),
                                client_version: client_version.clone(),
                                supports_openai_form_elicitation,
                            },
                        )
                        .await
                        .map(|()| None),
                    ClientRequest::ThreadQueueUpdate { params, .. } => self
                        .thread_queue_processor
                        .update(params)
                        .await
                        .map(|response| Some(response.into())),
                    ClientRequest::ThreadQueueReplace { params, .. } => self
                        .thread_queue_processor
                        .replace(params)
                        .await
                        .map(|response| Some(response.into())),
                    ClientRequest::ThreadQueueReplaceStatus { params, .. } => self
                        .thread_queue_processor
                        .replace_status(params)
                        .await
                        .map(|response| Some(response.into())),
                    ClientRequest::ThreadQueueDelete { params, .. } => self
                        .thread_queue_processor
                        .delete(params)
                        .await
                        .map(|response| Some(response.into())),
                    ClientRequest::ThreadQueueReorder { params, .. } => self
                        .thread_queue_processor
                        .reorder(params)
                        .await
                        .map(|response| Some(response.into())),
                    ClientRequest::ThreadQueueStart { params, .. } => self
                        .thread_queue_processor
                        .start(
                            params,
                            QueueOrigin {
                                request_id: request_id.clone(),
                                client_name: app_server_client_name.clone(),
                                client_version: client_version.clone(),
                                supports_openai_form_elicitation,
                            },
                            turn_start_cancellation,
                        )
                        .await
                        .map(|response| Some(response.into())),
                    ClientRequest::ThreadList { params, .. } => self
                        .thread_processor
                        .thread_list(params, mobile_observation_id.as_deref())
                        .await
                        .map(|response| Some(response.into())),
                    ClientRequest::ProjectList { params, .. } => {
                        self.project_processor.project_list(params).await
                    }
                    ClientRequest::ProjectRead { params, .. } => {
                        self.project_processor.project_read(params).await
                    }
                    ClientRequest::ProjectCreate { params, .. } => {
                        self.project_processor.project_create(params).await
                    }
                    ClientRequest::ProjectImport { params, .. } => {
                        self.project_processor.project_import(params).await
                    }
                    ClientRequest::ProjectUpdate { params, .. } => {
                        self.project_processor.project_update(params).await
                    }
                    ClientRequest::ProjectMove { params, .. } => {
                        self.project_processor.project_move(params).await
                    }
                    ClientRequest::ProjectDelete { params, .. } => {
                        self.project_processor.project_delete(params).await
                    }
                    ClientRequest::ThreadSearch { params, .. } => self
                        .thread_processor
                        .thread_search(params)
                        .await
                        .map(|response| Some(response.into())),
                    ClientRequest::ThreadLoadedList { params, .. } => self
                        .thread_processor
                        .thread_loaded_list(params)
                        .await
                        .map(|response| Some(response.into())),
                    ClientRequest::ThreadRead { params, .. } => self
                        .thread_processor
                        .thread_read(params)
                        .await
                        .map(|response| Some(response.into())),
                    ClientRequest::ThreadCommandOutputRead { params, .. } => self
                        .thread_processor
                        .thread_command_output_read(params)
                        .await
                        .map(|response| Some(response.into())),
                    ClientRequest::ThreadTurnsList { params, .. } => self
                        .thread_processor
                        .thread_turns_list(params)
                        .await
                        .map(|response| Some(response.into())),
                    ClientRequest::ThreadItemsList { params, .. } => self
                        .thread_processor
                        .thread_items_list(params)
                        .await
                        .map(|response| Some(response.into())),
                    ClientRequest::ThreadShellCommand { params, .. } => self
                        .thread_processor
                        .thread_shell_command(&request_id, params)
                        .await
                        .map(|response| Some(response.into())),
                    ClientRequest::GetConversationSummary { params, .. } => self
                        .thread_processor
                        .conversation_summary(params)
                        .await
                        .map(|response| Some(response.into())),
                    ClientRequest::SkillsList { params, .. } => {
                        self.catalog_processor.skills_list(params).await
                    }
                    ClientRequest::SkillsExtraRootsSet { params, .. } => {
                        self.catalog_processor.skills_extra_roots_set(params).await
                    }
                    ClientRequest::HooksList { params, .. } => self
                        .catalog_processor
                        .hooks_list(params, mobile_observation_id.as_deref())
                        .await,
                    ClientRequest::MarketplaceAdd { params, .. } => {
                        self.marketplace_processor.marketplace_add(params, &rpc_gate).await
                    }
                    ClientRequest::MarketplaceRemove { params, .. } => {
                        self.marketplace_processor.marketplace_remove(params).await
                    }
                    ClientRequest::MarketplaceUpgrade { params, .. } => {
                        self.marketplace_processor.marketplace_upgrade(params).await
                    }
                    ClientRequest::PluginList { params, .. } => {
                        self.plugin_processor.plugin_list(params).await
                    }
                    ClientRequest::PluginInstalled { params, .. } => {
                        self.plugin_processor.plugin_installed(params).await
                    }
                    ClientRequest::PluginRead { params, .. } => {
                        self.plugin_processor.plugin_read(params).await
                    }
                    ClientRequest::PluginSkillRead { params, .. } => {
                        self.plugin_processor.plugin_skill_read(params).await
                    }
                    ClientRequest::PluginShareSave { params, .. } => {
                        self.plugin_processor.plugin_share_save(params).await
                    }
                    ClientRequest::PluginShareUpdateTargets { params, .. } => {
                        self.plugin_processor
                            .plugin_share_update_targets(params)
                            .await
                    }
                    ClientRequest::PluginShareList { params, .. } => {
                        self.plugin_processor.plugin_share_list(params).await
                    }
                    ClientRequest::PluginShareCheckout { params, .. } => {
                        self.plugin_processor.plugin_share_checkout(params).await
                    }
                    ClientRequest::PluginShareDelete { params, .. } => {
                        self.plugin_processor.plugin_share_delete(params).await
                    }
                    ClientRequest::AppsRead { params, .. } => {
                        self.apps_processor.apps_read(params).await
                    }
                    ClientRequest::AppsInstalled { params, .. } => self
                        .apps_processor
                        .apps_installed(params)
                        .await
                        .map(|response| Some(response.into())),
                    ClientRequest::SkillsConfigWrite { params, .. } => {
                        self.catalog_processor.skills_config_write(params).await
                    }
                    ClientRequest::PluginInstall { params, .. } => {
                        self.plugin_processor.plugin_install(params).await
                    }
                    ClientRequest::PluginUninstall { params, .. } => {
                        self.plugin_processor.plugin_uninstall(params).await
                    }
                    ClientRequest::ModelProviderCapabilitiesRead { .. } => {
                        use codex_app_server_protocol_types::ModelProviderCapabilitiesReadResponse;
                        use codex_model_provider::ModelProvider;

                        Ok(Some(ModelProviderCapabilitiesReadResponse {
                            image_generation: ModelProvider::SUPPORTS_IMAGE_GENERATION,
                            web_search: ModelProvider::SUPPORTS_WEB_SEARCH,
                        }.into()))
                    }
                    ClientRequest::ModelList { params, .. } => {
                        self.catalog_processor.model_list(params).await
                    }
                    ClientRequest::ExperimentalFeatureList { params, .. } => {
                        self.catalog_processor
                            .experimental_feature_list(params)
                            .await
                    }
                    ClientRequest::PermissionProfileList { params, .. } => {
                        self.catalog_processor.permission_profile_list(params).await
                    }
                    ClientRequest::CollaborationModeList { params, .. } => {
                        self.catalog_processor
                            .collaboration_mode_list(params.unwrap_or_default())
                            .await
                    }
                    ClientRequest::TurnStart { params, .. } => {
                        self.turn_processor
                            .turn_start(
                                request_id.clone(),
                                params,
                                (app_server_client_name.clone(), client_version.clone()),
                                /*supports_openai_form_elicitation*/
                                supports_openai_form_elicitation,
                                turn_start_cancellation,
                                direct_turn_start.ok_or_else(|| {
                                    internal_error("turn/start has no admission owner")
                                })?,
                            )
                            .await
                    }
                    ClientRequest::TurnStartCancel { .. } => {
                        let status = if direct_turn_start_cancel
                            .as_ref()
                            .is_some_and(DirectTurnStartCancellation::cancel)
                        {
                            TurnStartCancelStatus::Cancelled
                        } else {
                            TurnStartCancelStatus::NotMatched
                        };
                        Ok(Some(TurnStartCancelResponse { status }.into()))
                    }
                    ClientRequest::ThreadInjectItems { params, .. } => self
                        .turn_processor
                        .thread_inject_items(params)
                        .await
                        .map(|response| Some(response.into())),
                    ClientRequest::TurnSteer { params, .. } => {
                        self.thread_queue_processor.steer(&request_id, params).await
                    }
                    ClientRequest::TurnCompact { params, .. } => self
                        .turn_processor
                        .turn_compact(params)
                        .await
                        .map(|response| Some(response.into())),
                    ClientRequest::TurnInterrupt { params, .. } => self
                        .turn_processor
                        .turn_interrupt(&request_id, params, &self.thread_queue_processor)
                        .await
                        .map(|response| response.map(Into::into)),
                    ClientRequest::BugCreate { params, .. } => {
                        self.turn_processor.bug_create(params).await
                    }
                    ClientRequest::McpServerRefresh { .. } => {
                        self.mcp_processor.mcp_server_refresh().await
                    }
                    ClientRequest::McpServerStatusList { params, .. } => {
                        self.mcp_processor
                            .mcp_server_status_list(&request_id, params)
                            .await
                    }
                    ClientRequest::McpResourceRead { params, .. } => {
                        self.mcp_processor.mcp_resource_read(params).await
                    }
                    ClientRequest::McpServerToolCall { params, .. } => {
                        self.mcp_processor.mcp_server_tool_call(params).await
                    }
                    ClientRequest::LoginAccount { params, .. } => {
                        self.account_processor
                            .login_account(request_id.clone(), params)
                            .await
                    }
                    ClientRequest::LogoutAccount { .. } => {
                        self.account_processor
                            .logout_account(request_id.clone())
                            .await
                    }
                    ClientRequest::CancelLoginAccount { params, .. } => {
                        self.account_processor.cancel_login_account(params).await
                    }
                    ClientRequest::GetAccount { params, .. } => {
                        self.account_processor.get_account(params).await
                    }
                    ClientRequest::GetAuthStatus { params, .. } => {
                        self.account_processor.get_auth_status(params).await
                    }
                    ClientRequest::GetAccountRateLimits { .. } => {
                        self.account_processor.get_account_rate_limits().await
                    }
                    ClientRequest::ConsumeAccountRateLimitResetCredit { params, .. } => {
                        self.account_processor
                            .consume_account_rate_limit_reset_credit(params)
                            .await
                    }
                    ClientRequest::GetAccountTokenUsage { .. } => {
                        self.account_processor.get_account_token_usage().await
                    }
                    ClientRequest::GetWorkspaceMessages { .. } => {
                        self.account_processor.get_workspace_messages().await
                    }
                    ClientRequest::SendAddCreditsNudgeEmail { params, .. } => {
                        self.account_processor
                            .send_add_credits_nudge_email(params)
                            .await
                    }
                    ClientRequest::GitDiffToRemote { params, .. } => {
                        git_diff_to_remote_response(params).await
                    }
                    ClientRequest::FuzzyFileSearch { params, .. } => self
                        .search_processor
                        .fuzzy_file_search(connection_id, params)
                        .await
                        .map(|response| Some(response.into())),
                    ClientRequest::FuzzyFileSearchSessionStart { params, .. } => self
                        .search_processor
                        .fuzzy_file_search_session_start_response(connection_id, params, &rpc_gate)
                        .await
                        .map(|response| Some(response.into())),
                    ClientRequest::FuzzyFileSearchSessionUpdate { params, .. } => self
                        .search_processor
                        .fuzzy_file_search_session_update_response(connection_id, params)
                        .await
                        .map(|response| Some(response.into())),
                    ClientRequest::FuzzyFileSearchSessionStop { params, .. } => self
                        .search_processor
                        .fuzzy_file_search_session_stop(connection_id, params)
                        .await
                        .map(|response| Some(response.into())),
                    ClientRequest::OneOffCommandExec { params, .. } => {
                        self.command_exec_processor
                            .one_off_command_exec(&request_id, params, &rpc_gate)
                            .await
                    }
                    ClientRequest::CommandExecWrite { params, .. } => {
                        self.command_exec_processor
                            .command_exec_write(request_id.clone(), params, &rpc_gate)
                            .await
                    }
                    ClientRequest::CommandExecResize { params, .. } => {
                        self.command_exec_processor
                            .command_exec_resize(request_id.clone(), params)
                            .await
                    }
                    ClientRequest::CommandExecTerminate { params, .. } => {
                        self.command_exec_processor
                            .command_exec_terminate(request_id.clone(), params)
                            .await
                    }
                    ClientRequest::ProcessSpawn { params, .. } => self
                        .process_exec_processor
                        .process_spawn(request_id.clone(), params, &rpc_gate)
                        .await
                        .map(|()| None),
                    ClientRequest::ProcessWriteStdin { params, .. } => {
                        self.process_exec_processor
                            .process_write_stdin(request_id.clone(), params, &rpc_gate)
                            .await
                    }
                    ClientRequest::ProcessKill { params, .. } => {
                        self.process_exec_processor
                            .process_kill(request_id.clone(), params)
                            .await
                    }
                    ClientRequest::ProcessResizePty { params, .. } => {
                        self.process_exec_processor
                            .process_resize_pty(request_id.clone(), params)
                            .await
                    }
                    ClientRequest::FeedbackUpload { params, .. } => {
                        self.feedback_processor.feedback_upload(params).await
                    }
                };

            if let Some(observation) = observation {
                observation.finish(if result.is_ok() { "handler_returned" } else { "error" },
                    serde_json::json!({"error_code":result.as_ref().err().map(|error| error.code),
                        "inline_response_payload":matches!(&result, Ok(Some(_)))}));
            }
            let response_observation = mobile_observation_id.as_deref()
                .filter(|_| !matches!(&result, Ok(None)))
                .map(|operation| codex_protocol::timing::observations::Span::start(
                    if operation.starts_with("local:") { "local_rpc_response" } else { "mobile_rpc_response" }, "", "", operation,
                    serde_json::json!({"boundary":"response_owner_not_peer_receipt"})));
            match result {
                Ok(Some(response)) => {
                    self.outgoing
                        .send_response_as(request_id.clone(), response)
                        .await;
                }
                Ok(None) => {}
                Err(error) => {
                    self.outgoing.send_error(request_id.clone(), error).await;
                }
            }
            if let Some(observation) = response_observation {
                observation.finish("owner_returned_not_peer_receipt", serde_json::Value::Null);
            }
            Ok(())
        })
    }
}
