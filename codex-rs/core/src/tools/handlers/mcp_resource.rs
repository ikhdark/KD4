//! The output object of the MCP resource tools with its preview budget.

use codex_protocol::models::ResponseInputItem;
use codex_protocol::protocol::TruncationPolicy;
use codex_tools::CanonicalToolResult;
use codex_tools::ToolOutput;
use codex_tools::ToolOutputOutcome;
use codex_tools::ToolOutputProjectionJsonPointer;
use codex_tools::ToolOutputProjectionMetadata;
use serde_json::Value;

use crate::FunctionCallError;
use crate::tools::context::FunctionToolOutput;
use crate::tools::context::ToolPayload;

// Argument, selector and access refusals below are decided before any request
// reaches an MCP server, so they settle with no effects. A failure after a
// request may have been sent keeps unknown effects: the server's are unknown.
use crate::tools::handlers::refusals::settled_recovery_failure;

mod arguments;
mod call_lifecycle;
mod inventory;
mod preview;
mod server_page;

use crate::tools::context::encoded_size_at_most;
use preview::project_mcp_resource_result;
use arguments::ListResourcesArgs;
use arguments::ReadResourceArgs;
use arguments::normalize_required_string;
use arguments::parse_args;
use arguments::parse_args_with_default;
use arguments::parse_arguments;
use arguments::take_selector;
use arguments::validate_optional_selector;
use call_lifecycle::execute_resource_call;
use inventory::RESOURCES;
use inventory::TEMPLATES;
use inventory::canonical_read_resource;
use inventory::resource_serialization_error;
use server_page::list_mcp_server_page;
use server_page::take_server_result;

// Child modules log under this module's path, so existing log filters keep matching.
const LOG_TARGET: &str = module_path!();

const MAX_PREDETERMINED_MCP_RESOURCE_POINTERS: usize = 64;

struct McpResourceToolOutput {
    visible: FunctionToolOutput,
    canonical: Value,
    preview_plan: McpResourcePreviewPlan,
    direct_preview_max_bytes: usize,
    direct_preview: serde_json::Map<String, Value>,
    recovery_pointers: Vec<ToolOutputProjectionJsonPointer>,
}

impl McpResourceToolOutput {
    fn code_mode_result_at_byte_limit(&self, max_bytes: usize) -> Value {
        let visible = if max_bytes == self.direct_preview_max_bytes {
            self.direct_preview.clone()
        } else {
            let preview = project_mcp_resource_result(&self.canonical, self.preview_plan, max_bytes);
            if encoded_size_at_most(&preview.fields, max_bytes).is_some() {
                preview.fields
            } else {
                serde_json::Map::new()
            }
        };
        let mut fields = self.canonical.as_object().cloned().unwrap_or_default();
        // The protocol's whole-result projection uses this bounded envelope
        // rather than displaying the exact script-visible resource bodies.
        fields.insert("mcp_resource_preview".into(), Value::Object(visible));
        Value::Object(fields)
    }
}

impl ToolOutput for McpResourceToolOutput {
    fn log_preview(&self) -> String {
        self.visible.log_preview()
    }

    fn success_for_logging(&self) -> bool {
        self.visible.success_for_logging()
    }

    fn outcome_for_logging(&self) -> ToolOutputOutcome {
        self.visible.outcome_for_logging()
    }

    fn outcome_context(&self) -> codex_tools::ToolOutputOutcomeContext {
        self.visible.outcome_context()
    }

    fn projection_metadata(&self) -> Option<ToolOutputProjectionMetadata> {
        let mut metadata = self.visible.projection_metadata()?;
        if !matches!(self.preview_plan, McpResourcePreviewPlan::Read) {
            metadata.merge_essential_from_json(&self.canonical);
        }
        // Read payloads are opaque server data, not native control receipts.
        metadata.predetermined_json_pointers = self.recovery_pointers.clone();
        Some(metadata)
    }

    fn requires_canonical_artifact(&self) -> bool {
        true
    }

    fn canonical_result(&self, _payload: &ToolPayload) -> Option<CanonicalToolResult> {
        Some(CanonicalToolResult::json(self.canonical.clone()))
    }

    fn to_response_item(&self, call_id: &str, payload: &ToolPayload) -> ResponseInputItem {
        self.visible.to_response_item(call_id, payload)
    }

    fn post_tool_use_response(&self, call_id: &str, payload: &ToolPayload) -> Option<Value> {
        self.visible.post_tool_use_response(call_id, payload)
    }

    fn code_mode_result(&self, _payload: &ToolPayload) -> Value {
        self.code_mode_result_at_byte_limit(self.direct_preview_max_bytes)
    }

    fn code_mode_result_with_budget(&self, _payload: &ToolPayload, budget: usize) -> Value {
        self.code_mode_result_at_byte_limit(TruncationPolicy::Tokens(budget).byte_budget())
    }
}

mod list_mcp_resource_templates;
mod list_mcp_resources;
mod read_mcp_resource;

pub use list_mcp_resources::ListMcpResourcesHandler;
pub use read_mcp_resource::ReadMcpResourceHandler;

// Keep the call sites' result shape explicit; the assembled canonical value
// is the sole source for rows and diagnostics displayed by all three tools.
#[derive(Clone, Copy)]
enum McpResourcePreviewPlan {
    Inventory { key: &'static str, aggregate: bool },
    Read,
}

fn serialize_function_output(
    plan: McpResourcePreviewPlan,
    canonical: Value,
    truncation_policy: TruncationPolicy,
) -> Result<McpResourceToolOutput, FunctionCallError> {
    // The registry skips an empty model body before it admits the artifact.
    // Allow a two-byte JSON receipt even under a nominally zero-byte policy.
    let max_bytes = (truncation_policy * 1.2).byte_budget().max(2);
    let mut preview = project_mcp_resource_result(&canonical, plan, max_bytes);
    let mut content =
        serde_json::to_string(&preview.fields).map_err(resource_serialization_error)?;
    // Keep the completed result recoverable even under a policy too small for
    // the minimal preview. The registry publishes the artifact independently.
    if content.len() > max_bytes {
        content = "{}".to_string();
        preview.fields.clear();
    }
    let success = canonical.get("error").is_none();
    Ok(McpResourceToolOutput {
        visible: FunctionToolOutput::from_text(content, Some(success)),
        canonical,
        preview_plan: plan,
        direct_preview_max_bytes: max_bytes,
        direct_preview: preview.fields,
        recovery_pointers: preview.pointers,
    })
}
