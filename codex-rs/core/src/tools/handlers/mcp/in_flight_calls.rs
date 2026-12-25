//! Owns sharing one dispatched MCP call between identical requests.

use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;

use codex_mcp::ToolInfo;
use codex_protocol::mcp::CallToolResult;
use codex_protocol::tool_failure::ToolFailure;
use codex_protocol::tool_failure::ToolFailureCode;
use serde_json::Value;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use crate::mcp_tool_call::HandledMcpToolCall;

const MCP_CALL_INTERRUPTED: &str =
    "MCP call interrupted; remote completion status is unknown. Check its outcome before retrying.";

#[derive(Clone, Eq, PartialEq)]
pub(super) struct McpJobKey {
    server: Arc<str>,
    tool: Arc<str>,
    call: Arc<str>,
    digest: [u8; 32],
    // Exact collision resolution; both map and lease share the same bytes.
    canonical: Arc<str>,
}

impl std::hash::Hash for McpJobKey {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        std::hash::Hash::hash(&(&self.server, &self.tool, &self.call, self.digest), state);
    }
}

/// Session-scoped in-flight calls sharing the original typed MCP result.
#[derive(Default)]
pub(crate) struct McpDeferredJobs {
    inner: std::sync::Mutex<HashMap<McpJobKey, watch::Sender<Option<Arc<HandledMcpToolCall>>>>>,
}

impl McpDeferredJobs {
    /// Include the turn-scoped call ID: distinct requested actions may have identical
    /// arguments and must not be silently merged.
    pub(super) fn job_key(tool_info: &ToolInfo, arguments: &Value, call_id: &str) -> McpJobKey {
        use sha2::Digest;
        let canonical = canonical_json(arguments);
        McpJobKey {
            server: Arc::from(tool_info.server_name.as_str()),
            tool: Arc::from(tool_info.tool.name.as_ref()),
            call: Arc::from(call_id),
            digest: sha2::Sha256::digest(canonical.as_bytes()).into(),
            canonical: Arc::from(canonical),
        }
    }
}

/// JSON text with object keys sorted at every level, independent of the
/// serializer's key-order feature, so equal arguments always share a key.
fn canonical_json(value: &Value) -> String {
    codex_config::schema::canonicalize(value).to_string()
}

impl McpDeferredJobs {

    fn reserve(&self, key: McpJobKey) -> (bool, watch::Receiver<Option<Arc<HandledMcpToolCall>>>) {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(sender) = inner.get(&key) {
            return (false, sender.subscribe());
        }
        let (sender, receiver) = watch::channel(None);
        inner.insert(key, sender);
        (true, receiver)
    }

    /// Join an identical in-flight call before dispatch. Keep the actual typed
    /// result on the original tool future; code mode owns yielding and cancellation.
    pub(super) async fn execute<C, F>(
        self: &Arc<Self>,
        key: McpJobKey,
        input: Value,
        cancellation: CancellationToken,
        call: C,
    ) -> Arc<HandledMcpToolCall>
    where
        C: FnOnce(Value) -> F,
        F: Future<Output = HandledMcpToolCall>,
    {
        let (owner, mut receiver) = self.reserve(key.clone());
        if owner {
            let lease = McpCallLease {
                jobs: Arc::clone(self),
                key,
                input,
            };
            let result = Arc::new(call(lease.input.clone()).await);
            {
                let inner = self
                    .inner
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if let Some(sender) = inner.get(&lease.key) {
                    sender.send_replace(Some(Arc::clone(&result)));
                }
            }
            drop(lease);
            return result;
        }
        let cancelled = cancellation.cancelled_owned();
        tokio::pin!(cancelled);
        loop {
            if let Some(result) = receiver.borrow_and_update().clone() {
                return result;
            }
            tokio::select! {
                _ = &mut cancelled => return cancelled_mcp_result(&key, input),
                changed = receiver.changed() => {
                    if changed.is_err() { return cancelled_mcp_result(&key, input); }
                }
            }
        }
    }
}

/// Reuses session extension data to share overlapping calls before dispatch.
pub(crate) fn session_deferred_jobs(
    session: &crate::session::session::Session,
) -> std::sync::Arc<McpDeferredJobs> {
    session
        .session_extension_data()
        .get_or_init(McpDeferredJobs::default)
}

fn cancelled_mcp_result(key: &McpJobKey, input: Value) -> Arc<HandledMcpToolCall> {
    let message = MCP_CALL_INTERRUPTED;
    // A waiter cannot certify what the shared dispatch owner accomplished.
    let mut failure = ToolFailure::new(ToolFailureCode::UncertainEffects, message);
    failure.details = Some(serde_json::json!({
        "owner_call_id": key.call.as_ref(),
        "server": key.server.as_ref(),
        "tool": key.tool.as_ref(),
        "phase": "shared_owner_interrupted",
    }));
    Arc::new(HandledMcpToolCall {
        result: CallToolResult::from_error_text(message.to_string()),
        tool_input: input,
        failure: Some(failure),
    })
}

struct McpCallLease {
    jobs: Arc<McpDeferredJobs>,
    key: McpJobKey,
    input: Value,
}

impl Drop for McpCallLease {
    fn drop(&mut self) {
        let mut inner = self
            .jobs
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let sender = inner.remove(&self.key);
        let displaced = sender.as_ref().and_then(|sender| {
            if sender.borrow().is_none() {
                sender.send_replace(Some(cancelled_mcp_result(
                    &self.key,
                    std::mem::take(&mut self.input),
                )))
            } else {
                None
            }
        });
        drop(inner);
        drop(displaced);
        drop(sender);
    }
}
