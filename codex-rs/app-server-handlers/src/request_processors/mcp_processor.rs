use super::config_errors::ConfigLoadResultExt;
use super::Arc;
use super::ClientResponsePayload;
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
use super::Result;
use super::ThreadManager;
use super::collect_mcp_server_status_snapshot_for_servers_with_detail;
use super::internal_error;
use super::invalid_params;
use super::invalid_request;
use super::read_mcp_resource_without_thread;
use super::thread_access::load_thread;
use codex_app_server_protocol_types::MCP_STATUS_MAX_PAGE_SIZE;
use codex_mcp::McpResourceReadResult;
use std::future::Future;

const SERVER_CURSOR_PREFIX: &str = "after:";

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
    thread_manager: Arc<ThreadManager>,
    config_manager: ConfigManager,
}

impl McpRequestProcessor {
    pub(crate) fn new(
        thread_manager: Arc<ThreadManager>,
        config_manager: ConfigManager,
    ) -> Self {
        Self {
            thread_manager,
            config_manager,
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
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        if params.limit.is_some_and(|limit| limit > MCP_STATUS_MAX_PAGE_SIZE) {
            return Err(invalid_request(format!(
                "limit must be between 0 and {MCP_STATUS_MAX_PAGE_SIZE}"
            )));
        }
        await_mcp_response(self.list_mcp_server_status(request_id, params)).await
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
            refresh_id,
        })
    }

    async fn load_threadless_mcp_config(&self) -> Result<Config, JSONRPCErrorError> {
        // Keep threadless inventory and resource reads on the same fresh, non-project
        // config. A resource read must not start a server from a cached older edit.
        self.config_manager
            .load_non_project_config()
            .await
            .map_config_load_error()
    }

    async fn list_mcp_server_status(
        &self,
        request_id: &ConnectionRequestId,
        params: ListMcpServerStatusParams,
    ) -> Result<ListMcpServerStatusResponse, JSONRPCErrorError> {
        let (config, thread) = match params.thread_id.as_deref() {
            Some(thread_id) => {
                let (_, thread) = load_thread(&self.thread_manager, thread_id).await?;
                let thread_config = thread.config_for_project_discovery().await;
                let config = self
                    .config_manager
                    .load_latest_config_for_thread(thread_config.as_ref())
                    .await
                    .map_config_load_error()?;
                (config, Some(thread))
            }
            None => (self.load_threadless_mcp_config().await?, None),
        };
        let mcp_manager = self.thread_manager.mcp_manager();
        let (mcp_config, runtime_context, runtime) = match thread {
            Some(thread) => {
                let mcp_config = thread.runtime_mcp_config(&config).await;
                let runtime = thread.current_mcp_runtime().await;
                (mcp_config, runtime.runtime_context().clone(), Some(runtime))
            }
            None => {
                let mcp_config = mcp_manager.runtime_config(&config).await;
                let runtime_context = McpRuntimeContext::new(
                    self.thread_manager.environment_manager(),
                    config.cwd.to_path_buf(),
                );
                (mcp_config, runtime_context, None)
            }
        };

        self.list_mcp_server_status_response(
            request_id.request_id.to_string(),
            params,
            mcp_config,
            runtime_context,
            runtime.as_ref().map(|runtime| runtime.manager()),
        )
        .await
    }

    async fn list_mcp_server_status_response(
        &self,
        request_id: String,
        params: ListMcpServerStatusParams,
        mcp_config: codex_mcp::McpConfig,
        runtime_context: McpRuntimeContext,
        thread_manager: Option<&codex_mcp::McpConnectionManager>,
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
                let last = cursor.strip_prefix(SERVER_CURSOR_PREFIX)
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

        let snapshot = collect_mcp_server_status_snapshot_for_servers_with_detail(
            &mcp_config,
            self.thread_manager.plugins_manager().workspace_access(),
            request_id,
            runtime_context,
            detail,
            &selected_server_names,
            thread_manager,
        )
        .await;

        let McpServerStatusSnapshot {
            mut server_infos,
            mut server_capabilities,
            mut tools_by_server,
            mut resources,
            mut resource_templates,
            tool_errors,
            resource_errors,
            server_names: admitted_servers,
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

        let data: Vec<McpServerStatus> = admitted_servers
            .iter()
            .map(|name| McpServerStatus {
                name: name.clone(),
                plugin_id: mcp_config
                    .mcp_server_catalog
                    .server(name)
                    .and_then(|server| server.source().plugin_attribution())
                    .map(|plugin| plugin.plugin_id().to_owned()),
                server_info: server_infos.remove(name),
                server_capabilities: server_capabilities.remove(name),
                tools: tools_by_server.remove(name).unwrap_or_default(),
                tool_errors: tool_errors_by_server.remove(name),
                resources: resources.remove(name).unwrap_or_default(),
                resource_templates: resource_templates.remove(name).unwrap_or_default(),
                resource_errors: resource_errors_by_server.remove(name).unwrap_or_default(),
            })
            .collect();

        let next_cursor = if end < total {
            selected_server_names.last().map(|name| format!("{SERVER_CURSOR_PREFIX}{name}"))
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
            let (_, thread) = load_thread(&self.thread_manager, &thread_id).await?;
            let result = thread.read_mcp_resource(&server, &uri).await;
            return Self::mcp_resource_read_response(result);
        }

        let config = self.load_threadless_mcp_config().await?;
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
            self.thread_manager.plugins_manager().workspace_access(),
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
        let (_, thread) = load_thread(&self.thread_manager, &thread_id).await?;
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
