use super::config_errors::ConfigLoadResultExt;
use super::Arc;
use super::AuthManager;
use super::ClientResponsePayload;
use super::CodexThread;
use super::Config;
use super::ConfigManager;
use super::ConnectionRequestId;
use super::JSONRPCErrorError;
use super::ListMcpServerStatusParams;
use super::ListMcpServerStatusResponse;
use super::McpResourceReadParams;
use super::McpResourceReadResponse;
use super::McpRuntimeContext;
use super::McpServerRefreshResponse;
use super::McpServerStatus;
use super::McpServerStatusDetail;
use super::McpServerStatusSnapshot;
use super::McpServerToolCallParams;
use super::McpServerToolCallResponse;
use super::McpSnapshotDetail;
use super::PathBuf;
use super::Result;
use super::ThreadId;
use super::ThreadManager;
use super::collect_mcp_server_status_snapshot_for_servers_with_detail;
use super::internal_error;
use super::invalid_params;
use super::invalid_request;
use super::read_mcp_resource_without_thread;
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
    config_manager: ConfigManager,
    status_sessions: McpStatusSessionCache,
}

impl McpRequestProcessor {
    pub(crate) fn new(
        auth_manager: Arc<AuthManager>,
        thread_manager: Arc<ThreadManager>,
        config_manager: ConfigManager,
    ) -> Self {
        Self {
            auth_manager,
            thread_manager,
            config_manager,
            status_sessions: McpStatusSessionCache::default(),
        }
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
            runtime_context,
            status_request,
        )
        .await
    }

    async fn list_mcp_server_status_response(
        &self,
        request_id: String,
        params: ListMcpServerStatusParams,
        mcp_config: codex_mcp::McpConfig,
        runtime_context: McpRuntimeContext,
        status_request: Option<McpStatusSessionRequest>,
    ) -> Result<ListMcpServerStatusResponse, JSONRPCErrorError> {
        let detail = match params.detail.unwrap_or(McpServerStatusDetail::Full) {
            McpServerStatusDetail::Full => McpSnapshotDetail::Full,
            McpServerStatusDetail::ToolsOnly => McpSnapshotDetail::ToolsOnly,
        };
        let mut server_names = codex_mcp::configured_mcp_servers(&mcp_config)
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
                detail,
                &selected_server_names,
                request,
            ).await,
            None => collect_mcp_server_status_snapshot_for_servers_with_detail(
                &mcp_config,
                request_id,
                runtime_context,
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
        let environment_manager = self.thread_manager.environment_manager();
        // This threadless resource-read path has no turn cwd or turn-selected
        // environment. Use config cwd only as the local stdio fallback; named
        // environment stdio MCPs must declare their own absolute cwd.
        let runtime_context =
            McpRuntimeContext::new(Arc::clone(&environment_manager), config.cwd.to_path_buf());

        let result = read_mcp_resource_without_thread(
            &mcp_config,
            runtime_context,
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
