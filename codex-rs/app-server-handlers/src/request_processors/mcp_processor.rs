use super::config_errors::ConfigLoadResultExt;
use super::Arc;
use super::AuthManager;
use super::ClientResponsePayload;
use super::CodexAuth;
use super::CodexThread;
use super::Config;
use super::ConfigManager;
use super::ConnectionRequestId;
use super::CoreMcpAuthStatus;
use super::JSONRPCErrorError;
use super::ListMcpServerStatusParams;
use super::ListMcpServerStatusResponse;
use super::McpResourceReadParams;
use super::McpResourceReadResponse;
use super::McpRuntimeContext;
use super::McpServerOauthLoginCompletedNotification;
use super::McpServerOauthLoginParams;
use super::McpServerOauthLoginResponse;
use super::McpServerRefreshResponse;
use super::McpServerStatus;
use super::McpServerStatusDetail;
use super::McpServerStatusSnapshot;
use super::McpServerToolCallParams;
use super::McpServerToolCallResponse;
use super::McpServerTransportConfig;
use super::McpSnapshotDetail;
use super::OutgoingMessageSender;
use super::PathBuf;
use super::Result;
use super::ServerNotification;
use super::ThreadId;
use super::ThreadManager;
use super::collect_mcp_server_status_snapshot_for_servers_with_detail;
use super::discover_supported_scopes_with_http_client;
use super::internal_error;
use super::invalid_params;
use super::invalid_request;
use super::perform_oauth_login_return_url_with_http_client;
use super::read_mcp_resource_without_thread;
use super::resolve_oauth_scopes;
use codex_app_server_protocol_types::MCP_OAUTH_MAX_TIMEOUT_SECS;
use codex_app_server_protocol_types::MCP_STATUS_MAX_PAGE_SIZE;
use codex_mcp::McpResourceReadResult;
use codex_mcp::McpStatusSessionCache;
use codex_mcp::McpStatusSessionRequest;
use std::future::Future;
use tokio_util::sync::CancellationToken;

async fn await_mcp_response<F, T>(
    response: F,
) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError>
where
    F: Future<Output = Result<T, JSONRPCErrorError>>,
    T: Into<ClientResponsePayload>,
{
    response.await.map(|response| Some(response.into()))
}

#[derive(Clone)]
pub(crate) struct McpRequestProcessor {
    auth_manager: Arc<AuthManager>,
    thread_manager: Arc<ThreadManager>,
    outgoing: Arc<OutgoingMessageSender>,
    config_manager: ConfigManager,
    status_sessions: McpStatusSessionCache,
}

impl McpRequestProcessor {
    pub(crate) fn new(
        auth_manager: Arc<AuthManager>,
        thread_manager: Arc<ThreadManager>,
        outgoing: Arc<OutgoingMessageSender>,
        config_manager: ConfigManager,
    ) -> Self {
        Self {
            auth_manager,
            thread_manager,
            outgoing,
            config_manager,
            status_sessions: McpStatusSessionCache::default(),
        }
    }

    pub(crate) async fn mcp_server_oauth_login(
        &self,
        params: McpServerOauthLoginParams,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        self.mcp_server_oauth_login_response(params)
            .await
            .map(|response| Some(response.into()))
    }

    pub(crate) async fn mcp_server_refresh(
        &self,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        self.mcp_server_refresh_response()
            .await
            .map(|response| Some(response.into()))
    }

    pub(crate) async fn mcp_server_status_list(
        &self,
        request_id: &ConnectionRequestId,
        params: ListMcpServerStatusParams,
        cancellation: CancellationToken,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        if params.limit.is_some_and(|limit| limit > MCP_STATUS_MAX_PAGE_SIZE) {
            return Err(invalid_request(format!(
                "limit must be between 0 and {MCP_STATUS_MAX_PAGE_SIZE}"
            )));
        }
        await_mcp_response(self.list_mcp_server_status(request_id, params, cancellation)).await
    }

    pub(crate) async fn mcp_resource_read(
        &self,
        params: McpResourceReadParams,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        await_mcp_response(self.read_mcp_resource(params)).await
    }

    pub(crate) async fn mcp_server_tool_call(
        &self,
        params: McpServerToolCallParams,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        self.call_mcp_server_tool(params)
            .await
            .map(|response| Some(response.into()))
    }

    async fn mcp_server_refresh_response(
        &self,
    ) -> Result<McpServerRefreshResponse, JSONRPCErrorError> {
        let refresh_id =
            crate::mcp_refresh::queue_strict_refresh(&self.thread_manager, &self.config_manager)
                .await
                .map_err(|err| internal_error(format!("failed to refresh MCP servers: {err}")))?;
        Ok(McpServerRefreshResponse {
            refresh_id: Some(refresh_id),
        })
    }

    async fn load_latest_config(
        &self,
        fallback_cwd: Option<PathBuf>,
    ) -> Result<Config, JSONRPCErrorError> {
        self.config_manager
            .load_latest_config(fallback_cwd)
            .await
            .map_config_load_error()
    }

    async fn load_thread(
        &self,
        thread_id: &str,
    ) -> Result<(ThreadId, Arc<CodexThread>), JSONRPCErrorError> {
        let thread_id = ThreadId::from_string(thread_id)
            .map_err(|err| invalid_request(format!("invalid thread id: {err}")))?;

        let thread = self
            .thread_manager
            .get_thread(thread_id)
            .await
            .map_err(|_| invalid_request(format!("thread not found: {thread_id}")))?;

        Ok((thread_id, thread))
    }

    async fn mcp_server_oauth_login_response(
        &self,
        params: McpServerOauthLoginParams,
    ) -> Result<McpServerOauthLoginResponse, JSONRPCErrorError> {
        let McpServerOauthLoginParams {
            name,
            thread_id,
            scopes,
            timeout_secs,
        } = params;
        if timeout_secs.is_some_and(|seconds| !(0..=MCP_OAUTH_MAX_TIMEOUT_SECS).contains(&seconds)) {
            return Err(invalid_request(format!(
                "timeoutSecs must be between 0 and {MCP_OAUTH_MAX_TIMEOUT_SECS}"
            )));
        }

        let auth = self.auth_manager.auth().await;
        let (mcp_config, runtime_context) = match thread_id.as_deref() {
            Some(thread_id) => {
                let (_, thread) = self.load_thread(thread_id).await?;
                let runtime = thread.current_mcp_runtime().await;
                (runtime.config().clone(), runtime.runtime_context().clone())
            }
            None => {
                let config = self.load_latest_config(/*fallback_cwd*/ None).await?;
                let mcp_config = self
                    .thread_manager
                    .mcp_manager()
                    .runtime_config(&config)
                    .await;
                let runtime_context = McpRuntimeContext::new(
                    self.thread_manager.environment_manager(),
                    config.cwd.to_path_buf(),
                );
                (mcp_config, runtime_context)
            }
        };
        let effective_servers = codex_mcp::effective_mcp_servers(&mcp_config, auth.as_ref());
        let Some(server) = effective_servers
            .get(&name)
            .and_then(codex_mcp::EffectiveMcpServer::configured_config)
        else {
            return Err(invalid_request(format!(
                "No MCP server named '{name}' found."
            )));
        };

        let (url, http_headers, env_http_headers) = match &server.transport {
            McpServerTransportConfig::StreamableHttp {
                url,
                http_headers,
                env_http_headers,
                ..
            } => (url.clone(), http_headers.clone(), env_http_headers.clone()),
            _ => {
                return Err(invalid_request(
                    "OAuth login is only supported for streamable HTTP servers.",
                ));
            }
        };

        let http_client = runtime_context
            .resolve_http_client(&name, server)
            .map_err(|err| {
                internal_error(format!("failed to resolve MCP server runtime: {err}"))
            })?;

        let discovered_scopes = if scopes.is_none() && server.scopes.is_none() {
            discover_supported_scopes_with_http_client(&server.transport, Arc::clone(&http_client))
                .await
        } else {
            None
        };
        let resolved_scopes =
            resolve_oauth_scopes(scopes, server.scopes.clone(), discovered_scopes);

        let handle = perform_oauth_login_return_url_with_http_client(
            &mcp_config.codex_home,
            &name,
            &url,
            mcp_config.mcp_oauth_credentials_store_mode,
            mcp_config.auth_keyring_backend_kind,
            http_headers,
            env_http_headers,
            &resolved_scopes.scopes,
            server.oauth_client_id(),
            server.oauth_resource.as_deref(),
            timeout_secs,
            mcp_config.mcp_oauth_callback_port,
            mcp_config.mcp_oauth_callback_url.as_deref(),
            http_client,
        )
        .await
        .map_err(|err| internal_error(format!("failed to login to MCP server '{name}': {err}")))?;
        let authorization_url = handle.authorization_url().to_string();
        let login_id = uuid::Uuid::new_v4().to_string();
        let notification_login_id = login_id.clone();
        let notification_name = name.clone();
        let notification_thread_id = thread_id;
        let outgoing = Arc::clone(&self.outgoing);

        tokio::spawn(async move {
            let (success, error) = match handle.wait().await {
                Ok(()) => (true, None),
                Err(err) => (false, Some(err.to_string())),
            };

            let notification = ServerNotification::McpServerOauthLoginCompleted(
                McpServerOauthLoginCompletedNotification {
                    name: notification_name,
                    login_id: Some(notification_login_id),
                    thread_id: notification_thread_id,
                    success,
                    error,
                },
            );
            outgoing.send_server_notification(notification).await;
        });

        Ok(McpServerOauthLoginResponse { authorization_url, login_id: Some(login_id) })
    }

    async fn list_mcp_server_status(
        &self,
        request_id: &ConnectionRequestId,
        params: ListMcpServerStatusParams,
        cancellation: CancellationToken,
    ) -> Result<ListMcpServerStatusResponse, JSONRPCErrorError> {
        let (config, thread) = match params.thread_id.as_deref() {
            Some(thread_id) => {
                let (_, thread) = self.load_thread(thread_id).await?;
                let thread_config = thread.config_for_project_discovery().await;
                let config = self
                    .config_manager
                    .load_latest_config_for_thread(thread_config.as_ref())
                    .await
                    .map_config_load_error()?;
                (config, Some(thread))
            }
            None => {
                // A retained catalog cannot rely on the short config cache:
                // the next status request must see edits even inside its TTL.
                let config = self
                    .config_manager
                    .load_non_project_config()
                    .await
                    .map_config_load_error()?;
                (config, None)
            }
        };
        let mcp_manager = self.thread_manager.mcp_manager();
        let codex_apps_tools_cache = mcp_manager.codex_apps_tools_cache();
        let auth_changes = self.auth_manager.auth_change_receiver();
        let auth = self.auth_manager.auth().await;
        // Reuse is limited to an anonymous, live status channel with no credential
        // load error. The authenticated path keeps per-request startup.
        let status_request = (thread.is_none() && auth.is_none() && self.auth_manager.check_auth_load().is_ok())
            .then(|| McpStatusSessionRequest::new(request_id.connection_id.0, cancellation, auth_changes));
        let (mcp_config, runtime_context) = match thread {
            Some(thread) => {
                let mcp_config = thread.runtime_mcp_config(&config).await;
                let runtime = thread.current_mcp_runtime().await;
                (mcp_config, runtime.runtime_context().clone())
            }
            None => {
                let mcp_config = mcp_manager.runtime_config(&config).await;
                let runtime_context = McpRuntimeContext::new(
                    self.thread_manager.environment_manager(),
                    config.cwd.to_path_buf(),
                );
                (mcp_config, runtime_context)
            }
        };

        self.list_mcp_server_status_response(
            request_id.request_id.to_string(),
            params,
            mcp_config,
            auth,
            runtime_context,
            codex_apps_tools_cache,
            status_request,
        )
        .await
    }

    async fn list_mcp_server_status_response(
        &self,
        request_id: String,
        params: ListMcpServerStatusParams,
        mcp_config: codex_mcp::McpConfig,
        auth: Option<CodexAuth>,
        runtime_context: McpRuntimeContext,
        codex_apps_tools_cache: codex_mcp::CodexAppsToolsCache,
        status_request: Option<McpStatusSessionRequest>,
    ) -> Result<ListMcpServerStatusResponse, JSONRPCErrorError> {
        let detail = match params.detail.unwrap_or(McpServerStatusDetail::Full) {
            McpServerStatusDetail::Full => McpSnapshotDetail::Full,
            McpServerStatusDetail::ToolsAndAuthOnly => McpSnapshotDetail::ToolsAndAuthOnly,
        };
        let mut server_names = codex_mcp::effective_mcp_servers(&mcp_config, auth.as_ref())
            .into_keys()
            .collect::<Vec<_>>();
        server_names.sort();

        let total = server_names.len();
        let limit = params.limit.unwrap_or(MCP_STATUS_MAX_PAGE_SIZE).max(1) as usize;
        let start = match params.cursor {
            Some(cursor) => {
                let last = cursor.strip_prefix("after:")
                    .ok_or_else(|| invalid_request("invalid MCP cursor; restart pagination"))?;
                server_names.partition_point(|name| name.as_str() <= last)
            }
            None => 0,
        };

        if start > total {
            return Err(invalid_request(format!(
                "cursor {start} exceeds total MCP servers {total}"
            )));
        }

        let end = start.saturating_add(limit).min(total);
        let selected_server_names = server_names[start..end].to_vec();

        let snapshot = match status_request {
            Some(request) => self.status_sessions.collect(
                &mcp_config,
                request_id,
                runtime_context,
                codex_apps_tools_cache,
                detail,
                &selected_server_names,
                request,
            ).await,
            None => collect_mcp_server_status_snapshot_for_servers_with_detail(
                &mcp_config,
                auth.as_ref(),
                request_id,
                runtime_context,
                codex_apps_tools_cache,
                detail,
                &selected_server_names,
            ).await,
        };

        let McpServerStatusSnapshot {
            mut server_infos,
            mut tools_by_server,
            mut resources,
            mut resource_templates,
            tool_errors,
            resource_errors,
            mut auth_statuses,
            mut auth_errors,
            server_names: _,
        } = snapshot;

        let mut tool_errors_by_server = std::collections::HashMap::<String, Vec<String>>::new();
        for error in tool_errors {
            tool_errors_by_server
                .entry(error.server)
                .or_default()
                .push(error.message);
        }

        let mut resource_errors_by_server = std::collections::HashMap::<String, Vec<String>>::new();
        for error in resource_errors {
            resource_errors_by_server
                .entry(error.server)
                .or_default()
                .push(error.message);
        }

        let data: Vec<McpServerStatus> = selected_server_names
            .iter()
            .map(|name| McpServerStatus {
                name: name.clone(),
                server_info: server_infos.remove(name),
                tools: tools_by_server.remove(name).unwrap_or_default(),
                tool_errors: tool_errors_by_server.remove(name),
                resources: resources.remove(name).unwrap_or_default(),
                resource_templates: resource_templates.remove(name).unwrap_or_default(),
                resource_errors: resource_errors_by_server.remove(name).unwrap_or_default(),
                auth_status: auth_statuses
                    .remove(name)
                    .unwrap_or(CoreMcpAuthStatus::Unsupported)
                    .into(),
                auth_error: auth_errors.remove(name).map(str::to_owned),
            })
            .collect();

        let next_cursor = if end < total {
            selected_server_names.last().map(|name| format!("after:{name}"))
        } else {
            None
        };

        Ok(ListMcpServerStatusResponse { data, next_cursor })
    }

    async fn read_mcp_resource(
        &self,
        params: McpResourceReadParams,
    ) -> Result<McpResourceReadResponse, JSONRPCErrorError> {
        let McpResourceReadParams {
            thread_id,
            server,
            uri,
        } = params;

        if let Some(thread_id) = thread_id {
            let (_, thread) = self.load_thread(&thread_id).await?;
            let result = thread.read_mcp_resource(&server, &uri).await;
            return Self::mcp_resource_read_response(result);
        }

        let config = self.load_latest_config(/*fallback_cwd*/ None).await?;
        let mcp_manager = self.thread_manager.mcp_manager();
        let mcp_config = mcp_manager.runtime_config(&config).await;
        let codex_apps_tools_cache = mcp_manager.codex_apps_tools_cache();
        let auth = self.auth_manager.auth().await;
        let environment_manager = self.thread_manager.environment_manager();
        // This threadless resource-read path has no turn cwd or turn-selected
        // environment. Use config cwd only as the local stdio fallback; named
        // environment stdio MCPs must declare their own absolute cwd.
        let runtime_context =
            McpRuntimeContext::new(Arc::clone(&environment_manager), config.cwd.to_path_buf());

        let result = read_mcp_resource_without_thread(
            &mcp_config,
            auth.as_ref(),
            runtime_context,
            codex_apps_tools_cache,
            &server,
            &uri,
        )
        .await
        .map_err(|error| internal_error(format!("{error:#}")))?;
        let McpResourceReadResult { contents } = result.try_into().map_err(|error| {
            internal_error(format!("failed to convert MCP resource read response: {error}"))
        })?;
        Ok(McpResourceReadResponse { contents })
    }

    fn mcp_resource_read_response(
        result: anyhow::Result<serde_json::Value>,
    ) -> Result<McpResourceReadResponse, JSONRPCErrorError> {
        result
            .map_err(|error| internal_error(format!("{error:#}")))
            .and_then(|result| {
                serde_json::from_value::<McpResourceReadResponse>(result).map_err(|error| {
                    internal_error(format!(
                        "failed to deserialize MCP resource read response: {error}"
                    ))
                })
            })
    }

    async fn call_mcp_server_tool(
        &self,
        params: McpServerToolCallParams,
    ) -> Result<McpServerToolCallResponse, JSONRPCErrorError> {
        let thread_id = params.thread_id.clone();
        let (_, thread) = self.load_thread(&thread_id).await?;
        let to_object = |entries: std::collections::BTreeMap<_, _>| {
            serde_json::Value::Object(entries.into_iter().collect())
        };
        let arguments = params.arguments.map(to_object);
        let meta =
            codex_protocol::mcp::with_tool_call_thread_id_meta(params.meta.map(to_object), &thread_id);

        thread
            .call_mcp_tool(&params.server, &params.tool, arguments, meta)
            .await
            .map(McpServerToolCallResponse::from)
            .map_err(|error| {
                if error.is::<codex_mcp::McpInputContractError>() {
                    return invalid_params(error.to_string());
                }
                let mut response = internal_error(format!("{error:#}"));
                if let Ok(error) = error.downcast::<codex_mcp::McpOutputContractError>() {
                    response.data = Some(serde_json::json!({
                        "callWasSent": true,
                        "unvalidatedResponse": error.into_unvalidated_response(),
                    }));
                }
                response
            })
    }
}
