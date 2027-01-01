use std::sync::Arc;

use anyhow::{Context, Result, bail};
use codex_async_utils::CurrentValue;
use codex_hooks::{HookMcpCall, HookMcpExecutor, MAX_MCP_HOOK_OUTPUT_BYTES};
use codex_protocol::ThreadId;
use futures::{FutureExt, future::BoxFuture};
use serde_json::Value;

use crate::session::McpRuntimeSnapshot;

const OUTPUT_COLLECTION_TIMED_OUT: &str = "MCP hook timed out while collecting output";

pub(crate) struct CoreHookMcpExecutor {
    pub(crate) runtime: Arc<CurrentValue<Option<Arc<McpRuntimeSnapshot>>>>,
    pub(crate) thread_id: ThreadId,
}

impl HookMcpExecutor for CoreHookMcpExecutor {
    fn execute(&self, call: HookMcpCall) -> BoxFuture<'_, Result<String>> {
        async move {
            // Pin one published generation without holding a session/state lock.
            // The manager retains its configured server and per-tool deny filters.
            let runtime = self.runtime.load().context("MCP runtime is unavailable")?;
            let result = runtime
                .manager()
                .call_tool_with_wall_deadline(
                    &call.server,
                    &call.tool,
                    Some(Value::Object(call.input)),
                    Some(serde_json::json!({"threadId": self.thread_id.to_string()})),
                    call.wall_deadline,
                    call.workspace_access.as_ref(),
                )
                .await?;
            let mut text = String::new();
            for content in &result.content {
                if tokio::time::Instant::now() >= call.wall_deadline {
                    bail!(OUTPUT_COLLECTION_TIMED_OUT);
                }
                if content.get("type").and_then(Value::as_str) == Some("text")
                    && let Some(part) = content.get("text").and_then(Value::as_str)
                {
                    let separator = usize::from(!text.is_empty());
                    if text.len().saturating_add(part.len()).saturating_add(separator)
                        > MAX_MCP_HOOK_OUTPUT_BYTES
                    {
                        return Err(HookMcpCall::output_limit_error());
                    }
                    if separator != 0 {
                        text.push('\n');
                    }
                    text.push_str(part);
                }
            }
            if tokio::time::Instant::now() >= call.wall_deadline {
                bail!(OUTPUT_COLLECTION_TIMED_OUT);
            }
            if result.is_error == Some(true) {
                bail!("MCP tool returned an error: {text}");
            }
            Ok(text)
        }.boxed()
    }
}
