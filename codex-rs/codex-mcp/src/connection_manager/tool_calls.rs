//! Tool dispatch, authorization contract checks and response validation.

use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use super::McpConnectionManager;
use crate::rmcp_client::CatalogUse;
use crate::tools::ToolInfo;
use anyhow::Context;
use anyhow::Result;
use anyhow::anyhow;
use codex_protocol::mcp::CallToolResult;
use codex_protocol::schema_validation::is_proved_violation;
use codex_protocol::schema_validation::proves_invalid;
use codex_rmcp_client::ToolCallObservation;

const HOOK_TIMED_OUT: &str = "MCP hook timed out; remote effects may be unknown";

/// Arguments did not match the selected MCP tool's wire contract.
#[derive(Debug, thiserror::Error)]
#[error("MCP tool `{server}/{tool}` requires object arguments matching its advertised input schema; no call was sent")]
pub struct McpInputContractError {
    server: String,
    tool: String,
}

/// The server completed a call but did not fulfill its advertised output
/// contract. The retained response is evidence of the call, not validated data.
#[derive(thiserror::Error)]
#[error("MCP tool `{server}/{tool}` completed, but its structuredContent does not fit its advertised output schema: {problem}")]
pub struct McpOutputContractError {
    server: String,
    tool: String,
    problem: String,
    unvalidated_response: CallToolResult,
}

impl McpOutputContractError {
    /// The whole answer, and above it what did not fit.
    pub fn into_answer(self) -> CallToolResult {
        let note = serde_json::json!({"type": "text", "text": self.to_string()});
        let mut answer = self.unvalidated_response;
        answer.content.insert(0, note);
        answer
    }

    /// The answer alone, for a caller that reports the problem itself.
    pub fn into_unvalidated_response(self) -> CallToolResult {
        self.unvalidated_response
    }
}

impl std::fmt::Debug for McpOutputContractError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Do not emit server payloads into diagnostic logs.
        std::fmt::Display::fmt(self, formatter)
    }
}

impl McpConnectionManager {
    /// Invoke the tool indicated by the (server, tool) pair.
    pub async fn call_tool(
        &self,
        server: &str,
        tool: &str,
        arguments: Option<serde_json::Value>,
        meta: Option<serde_json::Value>,
    ) -> Result<CallToolResult> {
        self.call_tool_inner(
            server,
            tool,
            None,
            arguments,
            meta,
            ToolCallObservation::default(),
        )
        .await
    }

    /// Match the approved model-facing contract against the catalog selected for dispatch.
    pub async fn call_tool_with_contract_observing_dispatch(
        &self,
        expected: &ToolInfo,
        arguments: Option<serde_json::Value>,
        meta: Option<serde_json::Value>,
        dispatch_started: &AtomicBool,
        on_dispatch: &(dyn Fn() + Sync),
    ) -> Result<CallToolResult> {
        self.call_tool_inner(
            &expected.server_name,
            expected.tool.name.as_ref(),
            Some(expected),
            arguments,
            meta,
            ToolCallObservation {
                dispatch_started: Some(dispatch_started),
                on_dispatch: Some(on_dispatch),
                ..Default::default()
            },
        )
        .await
    }

    /// Bound a hook's call without losing transport custody at the wall cutoff.
    pub async fn call_tool_with_wall_deadline(
        &self,
        server: &str,
        tool: &str,
        arguments: Option<serde_json::Value>,
        meta: Option<serde_json::Value>,
        deadline: tokio::time::Instant,
        workspace_access: Option<&tokio::sync::watch::Receiver<codex_config::types::WorkspacePluginPolicy>>,
    ) -> Result<CallToolResult> {
        if tokio::time::Instant::now() >= deadline {
            return Err(anyhow!(HOOK_TIMED_OUT));
        }
        let wall_timed_out = AtomicBool::new(false);
        let hook_admitted = || workspace_access.is_none_or(|access| access.borrow().enabled);
        let operation = self.call_tool_inner(
            server,
            tool,
            None,
            arguments,
            meta,
            ToolCallObservation {
                allow_dispatch: Some(&hook_admitted),
                wall_timed_out: Some(&wall_timed_out),
                ..Default::default()
            },
        );
        tokio::pin!(operation);
        tokio::select! {
            biased;
            _ = tokio::time::sleep_until(deadline) => {
                // Publish the cause before dropping the call. Ordinary callers
                // dropping this future never set the flag.
                wall_timed_out.store(true, Ordering::Relaxed);
                Err(anyhow!(HOOK_TIMED_OUT))
            }
            result = &mut operation => result,
        }
    }

    async fn call_tool_inner(
        &self,
        server: &str,
        tool: &str,
        expected: Option<&ToolInfo>,
        arguments: Option<serde_json::Value>,
        meta: Option<serde_json::Value>,
        observation: ToolCallObservation<'_>,
    ) -> Result<CallToolResult> {
        let client = self.client_by_name(server).await?;
        if !client.tool_filter.allows(tool) {
            return Err(anyhow!(
                "tool '{tool}' is disabled for MCP server '{server}'"
            ));
        }

        let catalog = client
            .settled_catalog(CatalogUse::Call)
            .await
            .map_err(|gap| anyhow!(gap.refusal(server, tool)))?;
        let contract = catalog
            .tools
            .iter()
            .find(|entry| entry.tool.name == tool)
            .ok_or_else(|| anyhow!("MCP tool `{server}/{tool}` is absent from the current catalog; no call was sent"))?;
        if let Some(expected) = expected {
            let wrapper = &self.clients[server];
            let live = self.with_server_metadata(wrapper.prepare_tool_for_model(contract.clone()));
            if !mcp_tool_contract_matches(expected, &live) {
                return Err(anyhow!(contract_changed(server, tool)));
            }
        }
        // The two contracts are independent, so the output one compiles while
        // the input one is awaited and the arguments are checked. It is cached
        // per catalog either way; nothing is dispatched before the input check.
        catalog.prepare_output_validator(tool, contract.tool.output_schema.as_ref());
        // A schema that does not compile proves nothing about the arguments: the server
        // checks them, as it does in any case.
        let input_validator = catalog.input_validator(tool, &contract.tool.input_schema).await.ok();
        let empty_arguments = serde_json::Value::Object(serde_json::Map::new());
        let input = arguments.as_ref().unwrap_or(&empty_arguments);
        if !input.is_object()
            || input_validator.is_some_and(|validator| proves_invalid(&validator, input))
        {
            return Err(McpInputContractError {
                server: server.to_owned(),
                tool: tool.to_owned(),
            }
            .into());
        }

        let validator = catalog
            .output_validator(tool, contract.tool.output_schema.as_ref())
            .await
            .unwrap_or_default();
        // Schema preparation can await a blocking worker. Do not send a call
        // under an approval checked against a catalog that has since changed.
        let contract_is_current = || client.current_catalog(CatalogUse::Call).is_ok_and(|current| {
            Arc::ptr_eq(&current, &catalog)
                || current.tools.iter().find(|entry| entry.tool.name == tool)
                    .is_some_and(|entry| mcp_tool_contract_matches(contract, entry))
        });
        client
            .settled_catalog(CatalogUse::Call)
            .await
            .map_err(|gap| anyhow!(gap.refusal(server, tool)))?;
        if !contract_is_current() {
            return Err(anyhow!("MCP tool catalog for `{server}` changed before dispatch; no call was sent"));
        }
        let allow_dispatch = || self.tool_plugin_provenance.admits(server)
            && observation.allow_dispatch.is_none_or(|admit| admit())
            // The transport can wait for liveness and progress registration.
            // Check again at each wire admission, including continuations.
            && contract_is_current();
        let result: rmcp::model::CallToolResult = client
            .client
            .call_tool_observed(
                tool.to_string(),
                arguments,
                meta,
                Some(client.tool_timeout),
                ToolCallObservation { allow_dispatch: Some(&allow_dispatch), ..observation },
            )
            .await
            .with_context(|| format!("tool call failed for `{server}/{tool}`"))?;
        let output_problem = validator.filter(|_| result.is_error != Some(true)).and_then(|validator| {
            let Some(content) = result.structured_content.as_ref() else {
                return Some("it is missing".to_string());
            };
            let error = validator.iter_errors(content).find(is_proved_violation)?;
            Some(format!("{} at `{}`", error.masked(), error.instance_path()))
        });

        let content = result
            .content
            .into_iter()
            .map(serde_json::to_value)
            .collect::<std::result::Result<Vec<_>, _>>()
            .with_context(|| content_not_encodable(server, tool))?;

        let response = CallToolResult {
            content,
            structured_content: result.structured_content,
            is_error: result.is_error,
            meta: result.meta.and_then(|meta| serde_json::to_value(meta).ok()),
        };
        if let Some(problem) = output_problem {
            return Err(McpOutputContractError {
                server: server.to_owned(),
                tool: tool.to_owned(),
                problem,
                unvalidated_response: response,
            }
            .into());
        }
        Ok(response)
    }
}

/// Callable aliases are assigned at aggregate presentation time; they do not
/// determine the provider contract or carry authority across a catalog change.
pub fn mcp_tool_contract_matches(sampled: &ToolInfo, live: &ToolInfo) -> bool {
    sampled.server_name == live.server_name
        && sampled.supports_parallel_tool_calls == live.supports_parallel_tool_calls
        && sampled.omit_tools_from == live.omit_tools_from
        && sampled.tool == live.tool
}

/// Arguments written for the sampled tool mean the same for the live one: only what describes
/// it differs. This does not carry an approval over, which needs the whole contract.
pub fn mcp_tool_takes_same_call(sampled: &ToolInfo, live: &ToolInfo) -> bool {
    sampled.server_name == live.server_name
        && sampled.supports_parallel_tool_calls == live.supports_parallel_tool_calls
        && sampled.omit_tools_from == live.omit_tools_from
        && sampled.tool.name == live.tool.name
        && sampled.tool.input_schema == live.tool.input_schema
        && sampled.tool.annotations == live.tool.annotations
}

fn contract_changed(server: &str, tool: &str) -> String {
    format!("MCP tool contract for `{server}/{tool}` changed since authorization; no call was sent")
}

fn content_not_encodable(server: &str, tool: &str) -> String {
    format!("MCP tool `{server}/{tool}` completed but its content could not be encoded; the call was sent. Check its effects before retrying")
}
