use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use codex_mcp::CODEX_APPS_MCP_SERVER_NAME;
use codex_mcp::McpServerCollection;
use codex_protocol::items::McpToolCallError;
use codex_protocol::items::McpToolCallItem;
use codex_protocol::items::McpToolCallStatus;
use codex_protocol::items::TurnItem;
use codex_protocol::mcp::CallToolResult;
use codex_protocol::models::ResponseInputItem;
use codex_protocol::models::function_call_output_content_items_to_text;
use codex_protocol::protocol::TruncationPolicy;
use codex_tools::CanonicalToolResult;
use codex_tools::ToolOutput;
use codex_tools::ToolOutputOutcome;
use codex_tools::ToolOutputProjectionJsonPointer;
use codex_tools::ToolOutputProjectionMetadata;
use rmcp::model::ListResourceTemplatesResult;
use rmcp::model::ListResourcesResult;
use rmcp::model::PaginatedRequestParams;
use rmcp::model::ReadResourceResult;
use serde::Deserialize;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::FunctionCallError;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use crate::tools::context::FunctionToolOutput;
use crate::tools::context::ToolPayload;
use crate::tools::context::boxed_tool_output;
use codex_protocol::protocol::McpInvocation;

// Argument, selector and access refusals below are decided before any request
// reaches an MCP server, so they settle with no effects. A failure after a
// request may have been sent keeps unknown effects: the server's are unknown.
use super::read_tool_output::settled_recovery_failure;

const MCP_RESOURCE_CALL_CANCELLED_MESSAGE: &str = "MCP resource call cancelled";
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

pub use list_mcp_resource_templates::ListMcpResourceTemplatesHandler;
pub use list_mcp_resources::ListMcpResourcesHandler;
pub use read_mcp_resource::ReadMcpResourceHandler;

fn model_can_access_mcp_server(turn: &TurnContext, server: &str) -> bool {
    turn.config.orchestrator_mcp_enabled || server != CODEX_APPS_MCP_SERVER_NAME
}

fn ensure_model_can_access_mcp_server(
    turn: &TurnContext,
    server: &str,
) -> Result<(), FunctionCallError> {
    if model_can_access_mcp_server(turn, server) {
        Ok(())
    } else {
        Err(settled_recovery_failure(FunctionCallError::RespondToModel(format!(
            "MCP server '{server}' is disabled by `orchestrator.mcp.enabled`"
        ))))
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum McpListStrategy {
    Exhaustive,
    ExplicitPage,
}

fn mcp_list_strategy(cursor: Option<&str>, page_only: bool) -> McpListStrategy {
    if page_only || cursor.is_some() {
        McpListStrategy::ExplicitPage
    } else {
        McpListStrategy::Exhaustive
    }
}

fn ensure_cursor_has_server(
    server: Option<&str>,
    cursor: Option<&str>,
) -> Result<(), FunctionCallError> {
    if server.is_none() && cursor.is_some() {
        Err(settled_recovery_failure(FunctionCallError::RespondToModel(
            "cursor can only be used when a server is specified".to_string(),
        )))
    } else {
        Ok(())
    }
}

async fn list_mcp_server_page<Page, Exhaustive, ExhaustiveFuture, Explicit, ExplicitFuture>(
    cursor: Option<String>,
    page_only: bool,
    exhaustive: Exhaustive,
    explicit: Explicit,
) -> Result<Page, FunctionCallError>
where
    Exhaustive: FnOnce() -> ExhaustiveFuture,
    ExhaustiveFuture: Future<Output = Result<Page, FunctionCallError>>,
    Explicit: FnOnce(Option<PaginatedRequestParams>) -> ExplicitFuture,
    ExplicitFuture: Future<Output = Result<Page, FunctionCallError>>,
{
    match mcp_list_strategy(cursor.as_deref(), page_only) {
        McpListStrategy::Exhaustive => exhaustive().await,
        McpListStrategy::ExplicitPage => {
            let params =
                cursor.map(|value| PaginatedRequestParams::default().with_cursor(Some(value)));
            explicit(params).await
        }
    }
}

fn take_server_result<Page>(
    mut collection: McpServerCollection<Page>,
    server: &str,
    operation: &str,
) -> Result<Page, FunctionCallError> {
    collection.results.remove(server).ok_or_else(|| {
        collection
            .errors
            .into_iter()
            .find(|error| error.server == server)
            .map_or_else(
                || {
                    FunctionCallError::RespondToModel(format!(
                        "{operation} failed: unknown MCP server '{server}'"
                    ))
                },
                |error| FunctionCallError::RespondToModel(error.message),
            )
    })
}

#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct ListResourcesArgs {
    /// Lists entries from all servers if not specified.
    #[serde(default)]
    server: Option<String>,
    #[serde(default)]
    cursor: Option<String>,
    #[serde(default)]
    page_only: bool,
}

impl ListResourcesArgs {
    fn normalize(self) -> Result<Self, FunctionCallError> {
        let server = normalize_optional_selector("server", self.server)?;
        let cursor = validate_optional_opaque_selector("cursor", self.cursor)?;
        ensure_cursor_has_server(server.as_deref(), cursor.as_deref())?;
        if self.page_only && server.is_none() {
            return Err(settled_recovery_failure(FunctionCallError::RespondToModel(
                "page_only can only be used when a server is specified".to_string(),
            )));
        }
        Ok(Self {
            server,
            cursor,
            page_only: self.page_only,
        })
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadResourceArgs {
    server: String,
    uri: String,
}

// Keep the call sites' result shape explicit; the assembled canonical value
// is the sole source for rows and diagnostics displayed by all three tools.
#[derive(Clone, Copy)]
enum McpResourcePreviewPlan {
    Inventory { key: &'static str, aggregate: bool },
    Read,
}

struct ListResourcesPayload;

impl ListResourcesPayload {
    fn from_single_server(
        _server: String,
        _result: ListResourcesResult,
        _truncation_policy: TruncationPolicy,
    ) -> Result<McpResourcePreviewPlan, FunctionCallError> {
        Ok(McpResourcePreviewPlan::Inventory {
            key: "resources",
            aggregate: false,
        })
    }

    fn from_all_servers(
        _collection: McpServerCollection<ListResourcesResult>,
        _truncation_policy: TruncationPolicy,
    ) -> Result<McpResourcePreviewPlan, FunctionCallError> {
        Ok(McpResourcePreviewPlan::Inventory {
            key: "resources",
            aggregate: true,
        })
    }
}

struct ListResourceTemplatesPayload;

impl ListResourceTemplatesPayload {
    fn from_single_server(
        _server: String,
        _result: ListResourceTemplatesResult,
        _truncation_policy: TruncationPolicy,
    ) -> Result<McpResourcePreviewPlan, FunctionCallError> {
        Ok(McpResourcePreviewPlan::Inventory {
            key: "resourceTemplates",
            aggregate: false,
        })
    }

    fn from_all_servers(
        _collection: McpServerCollection<ListResourceTemplatesResult>,
        _truncation_policy: TruncationPolicy,
    ) -> Result<McpResourcePreviewPlan, FunctionCallError> {
        Ok(McpResourcePreviewPlan::Inventory {
            key: "resourceTemplates",
            aggregate: true,
        })
    }
}

type ReadResourcePayload = McpResourcePreviewPlan;

impl McpResourcePreviewPlan {
    fn new(
        _server: String,
        _uri: String,
        _result: ReadResourceResult,
        _truncation_policy: TruncationPolicy,
    ) -> Result<Self, FunctionCallError> {
        Ok(Self::Read)
    }
}

// The preview and artifact are projections of the same captured value. Charge each
// candidate at most once per representation and account for delimiters and the
// worst-case counter envelope before admitting any row.
struct PreviewBudget {
    remaining: usize,
}

impl PreviewBudget {
    fn take(&mut self, value: &impl Serialize) -> bool {
        // All inserted map fields are priced as [key,value], which bounds the
        // field's punctuation. An extra byte also covers the array comma.
        let Some(limit) = self.remaining.checked_sub(1) else {
            return false;
        };
        let Some(size) = encoded_size_at_most(value, limit) else {
            return false;
        };
        self.remaining -= size + 1;
        true
    }

    fn with_allowance(&mut self, allowance: usize, f: impl FnOnce(&mut Self)) {
        let allowance = allowance.min(self.remaining);
        let mut restricted = Self {
            remaining: allowance,
        };
        f(&mut restricted);
        self.remaining -= allowance - restricted.remaining;
    }
}

fn encoded_size_at_most(value: &impl Serialize, remaining: usize) -> Option<usize> {
    struct SizeWriter(usize);
    impl std::io::Write for SizeWriter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0 = self.0.checked_sub(bytes.len()).ok_or_else(|| {
                std::io::Error::other("MCP preview candidate exceeds its remaining budget")
            })?;
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut writer = SizeWriter(remaining);
    serde_json::to_writer(&mut writer, value).ok()?;
    Some(remaining - writer.0)
}

#[derive(Default)]
struct McpResourcePreview {
    fields: serde_json::Map<String, Value>,
    pointers: Vec<ToolOutputProjectionJsonPointer>,
    reduced: bool,
    omitted_metadata: usize,
}

impl McpResourcePreview {
    fn pointer(&mut self, key: &str, component: &str, field: Option<&str>) {
        if self.pointers.len() == MAX_PREDETERMINED_MCP_RESOURCE_POINTERS {
            return;
        }
        let escaped = component.replace('~', "~0").replace('/', "~1");
        let (id, pointer) = match field {
            Some(field) => (
                format!("mcp-resource:{key}:{component}:{field}"),
                format!("/{key}/{escaped}/{field}"),
            ),
            None => (
                format!("mcp-resource:{key}:{component}"),
                format!("/{key}/{escaped}"),
            ),
        };
        self.pointers
            .push(ToolOutputProjectionJsonPointer { id, pointer });
    }

    fn row_pointer(&mut self, key: &str, index: usize, field: Option<&str>) {
        self.reduced = true;
        if self.pointers.len() < MAX_PREDETERMINED_MCP_RESOURCE_POINTERS {
            self.pointer(key, &index.to_string(), field);
        }
    }

    fn copy_metadata(&mut self, canonical: &Value, budget: &mut PreviewBudget) {
        for key in ["error", "server", "uri", "nextCursor"] {
            let Some(value) = canonical.get(key).filter(|value| !value.is_null()) else {
                continue;
            };
            if budget.take(&(key, value)) {
                self.fields.insert(key.to_string(), value.clone());
            } else {
                self.omitted_metadata += 1;
            }
        }
        if let Some(cursors) = canonical.get("nextCursors").and_then(Value::as_object) {
            let mut visible = serde_json::Map::new();
            for (server, cursor) in cursors {
                if budget.take(&(server, cursor)) {
                    visible.insert(server.clone(), cursor.clone());
                } else {
                    self.omitted_metadata += 1;
                }
            }
            if !visible.is_empty() {
                self.fields
                    .insert("nextCursors".into(), Value::Object(visible));
            }
        }
    }

    fn copy_errors(&mut self, errors: &[Value], all_failed: bool, budget: &mut PreviewBudget) {
        let mut visible = Vec::new();
        for error in errors {
            if all_failed && visible.len() == 3 {
                break;
            }
            let (Some(server), Some(message)) =
                (error["server"].as_str(), error["message"].as_str())
            else {
                continue;
            };
            let candidate = serde_json::json!({
                "server": bounded_prefix(server, 128).as_ref(),
                "message": bounded_prefix(message, 256).as_ref(),
            });
            if !budget.take(&candidate) {
                continue;
            }
            self.reduced |= &candidate != error;
            visible.push(candidate);
        }
        let omitted = errors.len() - visible.len();
        if omitted > 0 {
            self.reduced = true;
            self.fields
                .insert("omittedErrorCount".into(), Value::from(omitted));
        }
        if !visible.is_empty() {
            self.fields.insert("errors".into(), Value::Array(visible));
        }
    }

    fn copy_inventory(
        &mut self,
        key: &str,
        entries: &[Value],
        single_server: bool,
        budget: &mut PreviewBudget,
    ) {
        let mut visible = Vec::new();
        let mut omitted_servers = BTreeSet::new();
        let mut visible_servers = BTreeSet::new();
        for (index, entry) in entries.iter().enumerate() {
            let Some(fields) = entry.as_object() else {
                self.row_pointer(key, index, None);
                continue;
            };
            if budget.remaining <= 1 {
                self.row_pointer(key, index, None);
                if !single_server && let Some(server) = fields.get("server").and_then(Value::as_str) {
                    omitted_servers.insert(server);
                }
                continue;
            }
            let candidate: BTreeMap<_, _> = fields
                .iter()
                .filter(|(name, _)| !single_server || name.as_str() != "server")
                .map(|(name, value)| (name.as_str(), value))
                .collect();
            if budget.take(&candidate) {
                if let Some(server) = candidate.get("server").and_then(|value| value.as_str()) {
                    visible_servers.insert(server);
                }
                visible.push(Value::Object(
                    candidate
                        .into_iter()
                        .map(|(name, value)| (name.to_string(), value.clone()))
                        .collect(),
                ));
                continue;
            }
            self.row_pointer(key, index, None);
            if let Some(compact) = fit_inventory_entry(&candidate, budget) {
                if let Some(server) = candidate.get("server").and_then(|value| value.as_str()) {
                    visible_servers.insert(server);
                }
                visible.push(compact);
            } else if !single_server && let Some(server) = entry["server"].as_str() {
                omitted_servers.insert(server);
            }
        }
        let omitted = entries.len() - visible.len();
        if omitted > 0 {
            self.fields
                .insert("omittedCount".into(), Value::from(omitted));
        }
        self.fields.insert(key.into(), Value::Array(visible));

        let mut remaining_servers = Vec::new();
        for server in omitted_servers.difference(&visible_servers) {
            if budget.take(&server) {
                remaining_servers.push(Value::from(*server));
            } else {
                self.omitted_metadata += 1;
            }
        }
        if !remaining_servers.is_empty() {
            self.fields
                .insert("remainingServers".into(), Value::Array(remaining_servers));
        }
    }

    fn copy_contents(&mut self, contents: &[Value], budget: &mut PreviewBudget) {
        // Preserve exact small results. Binary bodies are always opt-in.
        if contents.iter().all(|content| content.get("blob").is_none()) && budget.take(&contents) {
            self.fields.insert("contents".into(), Value::from(contents.to_vec()));
            return;
        }

        let mut visible = Vec::new();
        for (index, content) in contents.iter().enumerate() {
            if budget.remaining < 3 {
                break;
            }
            // Don't let an early large result consume the allowance for later
            // useful rows. Small rows still keep their original wire shape.
            let allowance = if index + 1 < contents.len() {
                budget.remaining / 2
            } else {
                budget.remaining
            };
            budget.with_allowance(allowance, |budget| {
                let shifted = visible.len() != index;
                if let Some(blob) = content.get("blob").and_then(Value::as_str) {
                    let mut compact = content_identity(content, budget.remaining).unwrap_or_default();
                    compact.insert("encodedBytes".into(), Value::from(blob.len()));
                    compact.insert("omitted".into(), Value::Bool(true));
                    compact.insert(
                        "blobPointer".into(),
                        Value::from(format!("/contents/{index}/blob")),
                    );
                    compact.insert("sourceIndex".into(), Value::from(index));
                    let compact = Value::Object(compact);
                    if budget.take(&compact) {
                        self.reduced = true;
                        visible.push(compact);
                    }
                    return;
                }
                if !shifted && budget.take(content) {
                    visible.push(content.clone());
                    return;
                }
                if shifted && let Some(row) = content.as_object() {
                    // Price without cloning potentially oversized content.
                    let source_index = Value::from(index);
                    let mut indexed: BTreeMap<&str, &Value> =
                        row.iter().map(|(key, value)| (key.as_str(), value)).collect();
                    indexed.insert("sourceIndex", &source_index);
                    if budget.take(&indexed) {
                        let mut row = row.clone();
                        row.insert("sourceIndex".into(), source_index);
                        visible.push(Value::Object(row));
                        return;
                    }
                }
                if let Some(text) = content.get("text").and_then(Value::as_str)
                    && let Some(compact) = fit_resource_text(content, index, text, budget)
                {
                    visible.push(compact);
                    self.reduced = true;
                }
            });
        }
        let omitted = contents.len() - visible.len();
        if omitted > 0 {
            self.reduced = true;
            self.fields
                .insert("omittedCount".into(), Value::from(omitted));
        }
        self.fields.insert("contents".into(), Value::Array(visible));
    }
}

fn fit_inventory_entry(
    entry: &BTreeMap<&str, &Value>,
    budget: &mut PreviewBudget,
) -> Option<Value> {
    // Never elide or shorten the selector or server identity. A resource that
    // cannot fit with those fields is skipped in favor of later useful rows.
    let identity = ["server", "uri", "uriTemplate", "name"];
    let mut compact: serde_json::Map<_, _> = identity
        .into_iter()
        .filter_map(|key| {
            entry.get(key).and_then(|value| {
                encoded_size_at_most(*value, budget.remaining)
                    .map(|_| (key.to_string(), (*value).clone()))
            })
        })
        .collect();
    if identity
        .into_iter()
        .any(|key| entry.contains_key(key) && !compact.contains_key(key))
    {
        return None;
    }
    let max_description = budget.remaining.saturating_div(2).min(160);
    if max_description >= 3
        && let Some(description) = entry.get("description").and_then(|value| value.as_str())
    {
        compact.insert(
            "description".into(),
            Value::from(bounded_prefix(description, max_description).as_ref()),
        );
        if budget.take(&compact) {
            return Some(Value::Object(compact));
        }
        compact.shift_remove("description");
    }
    budget.take(&compact).then_some(Value::Object(compact))
}

fn content_identity(content: &Value, limit: usize) -> Option<serde_json::Map<String, Value>> {
    let mut compact = serde_json::Map::new();
    let uri = content.get("uri")?;
    encoded_size_at_most(uri, limit)?;
    compact.insert("uri".into(), uri.clone());
    if let Some(mime_type) = content.get("mimeType")
        && encoded_size_at_most(mime_type, limit).is_some()
    {
        compact.insert("mimeType".into(), mime_type.clone());
    }
    Some(compact)
}

fn fit_resource_text(
    content: &Value,
    index: usize,
    text: &str,
    budget: &mut PreviewBudget,
) -> Option<Value> {
    let mut compact = content_identity(content, budget.remaining)?;
    compact.insert("sourceIndex".into(), Value::from(index));
    let identity_bytes = encoded_size_at_most(&compact, budget.remaining)?;
    let mut limit = budget.remaining.saturating_sub(identity_bytes + 11);
    while limit >= 3 {
        compact.insert(
            "text".into(),
            Value::from(bounded_prefix(text, limit).as_ref()),
        );
        if budget.take(&compact) {
            return Some(Value::Object(compact));
        }
        // Escapes can expand a byte as much as sixfold. Reduce geometrically,
        // so fitting the one bounded preview never rescans accumulated rows.
        limit /= 2;
    }
    None
}

fn bounded_prefix(text: &str, max_bytes: usize) -> std::borrow::Cow<'_, str> {
    if text.len() <= max_bytes {
        return text.into();
    }
    if max_bytes < 3 {
        return "".into();
    }
    let byte_end = text.floor_char_boundary(max_bytes - 3);
    format!("{}…", &text[..byte_end]).into()
}

fn project_mcp_resource_result(
    canonical: &Value,
    plan: McpResourcePreviewPlan,
    max_bytes: usize,
) -> McpResourcePreview {
    let (key, all_servers) = match plan {
        McpResourcePreviewPlan::Inventory { key, aggregate } => (key, aggregate),
        McpResourcePreviewPlan::Read => ("contents", false),
    };
    let rows = canonical[key]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    let errors = canonical["errors"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    let cursor_count = canonical["nextCursors"]
        .as_object()
        .map_or(0, serde_json::Map::len);
    let mut reserve = serde_json::json!({"truncated": true});
    reserve[key] = serde_json::json!([]);
    if !rows.is_empty() {
        reserve["omittedCount"] = Value::from(rows.len());
    }
    if !errors.is_empty() {
        reserve["errors"] = serde_json::json!([]);
        reserve["omittedErrorCount"] = Value::from(errors.len());
    }
    if all_servers && !rows.is_empty() {
        reserve["remainingServers"] = serde_json::json!([]);
    }
    if cursor_count > 0 {
        reserve["nextCursors"] = serde_json::json!({});
    }
    // Five singleton fields (including opaque read metadata), every cursor,
    // and at most one omitted server name per row may contribute to the count.
    reserve["omittedMetadataCount"] = Value::from(
        5usize
            .saturating_add(cursor_count)
            .saturating_add(rows.len()),
    );
    let mut preview = McpResourcePreview::default();
    let Some(envelope_bytes) = encoded_size_at_most(&reserve, max_bytes) else {
        preview.fields.insert("truncated".into(), Value::Bool(true));
        return preview;
    };
    let mut budget = PreviewBudget {
        remaining: max_bytes - envelope_bytes,
    };
    budget.with_allowance((max_bytes / 4).min(8192), |budget| {
        preview.copy_metadata(canonical, budget);
        preview.copy_errors(errors, canonical.get("error").is_some(), budget);
    });
    if key == "contents" {
        // Root metadata is preserved in the artifact, not sent by default.
        preview.omitted_metadata += usize::from(canonical.get("_meta").is_some());
        preview.copy_contents(rows, &mut budget);
    } else {
        preview.copy_inventory(key, rows, !all_servers, &mut budget);
    }
    if preview.omitted_metadata > 0 {
        preview.fields.insert(
            "omittedMetadataCount".into(),
            Value::from(preview.omitted_metadata),
        );
    }
    if preview.reduced || preview.omitted_metadata > 0 {
        preview.fields.insert("truncated".into(), Value::Bool(true));
    }
    preview
}

fn call_tool_result_from_content(content: &str, success: Option<bool>) -> CallToolResult {
    CallToolResult {
        content: vec![serde_json::json!({"type": "text", "text": content})],
        structured_content: None,
        is_error: success.map(|value| !value),
        meta: None,
    }
}

async fn emit_tool_call_begin(
    session: &Arc<Session>,
    turn: &TurnContext,
    call_id: &str,
    invocation: McpInvocation,
) {
    let McpInvocation {
        server,
        tool,
        arguments,
    } = invocation;
    let item = TurnItem::McpToolCall(McpToolCallItem {
        id: call_id.to_string(),
        server,
        tool,
        arguments: arguments.unwrap_or(Value::Null),
        connector_id: None,
        mcp_app_resource_uri: None,
        link_id: None,
        app_name: None,
        template_id: None,
        action_name: None,
        plugin_id: None,
        status: McpToolCallStatus::InProgress,
        result: None,
        error: None,
        duration: None,
    });
    session.emit_turn_item_started(turn, &item).await;
}

async fn emit_tool_call_end(
    session: &Arc<Session>,
    turn: &TurnContext,
    call_id: &str,
    invocation: McpInvocation,
    duration: Duration,
    result: Result<CallToolResult, String>,
) {
    let (status, result, error) = match result {
        Ok(result) if result.is_error.unwrap_or(false) => {
            (McpToolCallStatus::Failed, Some(result), None)
        }
        Ok(result) => (McpToolCallStatus::Completed, Some(result), None),
        Err(message) => (
            McpToolCallStatus::Failed,
            None,
            Some(McpToolCallError { message }),
        ),
    };
    let McpInvocation {
        server,
        tool,
        arguments,
    } = invocation;
    let item = TurnItem::McpToolCall(McpToolCallItem {
        id: call_id.to_string(),
        server,
        tool,
        arguments: arguments.unwrap_or(Value::Null),
        connector_id: None,
        mcp_app_resource_uri: None,
        link_id: None,
        app_name: None,
        template_id: None,
        action_name: None,
        plugin_id: None,
        status,
        result,
        error,
        duration: Some(duration),
    });
    session.emit_turn_item_completed(turn, item).await;
}

async fn execute_resource_call<F>(
    session: &Arc<Session>,
    turn: &Arc<TurnContext>,
    call_id: &str,
    invocation: McpInvocation,
    cancellation_token: CancellationToken,
    operation: F,
) -> Result<Box<dyn crate::tools::context::ToolOutput>, FunctionCallError>
where
    F: Future<Output = Result<McpResourceToolOutput, FunctionCallError>>,
{
    // Track the ordered pair in the session. Scheduling the task and filling
    // this one-slot handoff never wait for the rollout or live event channels.
    let (finished, completion) = tokio::sync::oneshot::channel();
    let event_session = Arc::clone(session);
    let event_turn = Arc::clone(turn);
    let event_call_id = call_id.to_owned();
    let start = Instant::now();
    session.terminal_tasks.spawn(async move {
        emit_tool_call_begin(
            &event_session,
            &event_turn,
            &event_call_id,
            invocation.clone(),
        )
        .await;
        let (duration, result) = completion.await.unwrap_or_else(|_| {
            (
                start.elapsed(),
                Err(MCP_RESOURCE_CALL_CANCELLED_MESSAGE.to_string()),
            )
        });
        emit_tool_call_end(
            &event_session,
            &event_turn,
            &event_call_id,
            invocation,
            duration,
            result,
        )
        .await;
    });

    tokio::pin!(operation);
    let result = if cancellation_token.is_cancelled() {
        // Do not poll the operation if cancellation precedes its first poll.
        Err(settled_recovery_failure(FunctionCallError::RespondToModel(
            MCP_RESOURCE_CALL_CANCELLED_MESSAGE.into(),
        )))
    } else {
        tokio::select! {
            biased;
            result = &mut operation => result,
            _ = cancellation_token.cancelled() => Err(FunctionCallError::RespondToModel(
                MCP_RESOURCE_CALL_CANCELLED_MESSAGE.to_string(),
            )),
        }
    };
    let duration = start.elapsed();
    let terminal_result = match result.as_ref() {
        Ok(output) => {
            let content = function_call_output_content_items_to_text(&output.visible.body)
                .unwrap_or_default();
            if output.visible.success == Some(false) {
                // Keep the legacy error half of the event contract for
                // all-server failure; the tool result still owns its artifact.
                Err(content)
            } else {
                Ok(call_tool_result_from_content(
                    &content,
                    output.visible.success,
                ))
            }
        }
        Err(err) => Err(err.to_string()),
    };
    if finished.send((duration, terminal_result)).is_err() {
        tracing::warn!(%call_id, "MCP resource event task ended before completion was handed off");
    }

    result.map(boxed_tool_output)
}

fn normalize_optional_string(input: Option<String>) -> Option<String> {
    input.and_then(|value| {
        let trimmed = value.trim().to_string();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed)
        }
    })
}

fn normalize_required_string(field: &str, value: String) -> Result<String, FunctionCallError> {
    match normalize_optional_string(Some(value)) {
        Some(normalized) => Ok(normalized),
        None => Err(settled_recovery_failure(FunctionCallError::RespondToModel(format!(
            "{field} must be provided"
        )))),
    }
}

fn normalize_optional_selector(
    field: &str,
    value: Option<String>,
) -> Result<Option<String>, FunctionCallError> {
    value
        .map(|value| {
            normalize_optional_string(Some(value)).ok_or_else(|| {
                settled_recovery_failure(FunctionCallError::RespondToModel(format!(
                    "{field} must not be blank; omit it to use the default behavior"
                )))
            })
        })
        .transpose()
}

fn validate_optional_opaque_selector(
    field: &str,
    value: Option<String>,
) -> Result<Option<String>, FunctionCallError> {
    value
        .map(|value| {
            if value.trim().is_empty() {
                Err(settled_recovery_failure(FunctionCallError::RespondToModel(format!(
                    "{field} must not be blank; omit it to use the default behavior"
                ))))
            } else {
                Ok(value)
            }
        })
        .transpose()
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

fn collection_page_error(meta: Option<&rmcp::model::MetaObject>) -> Option<&str> {
    meta.and_then(|meta| meta.get("codex/collectionError"))
        .and_then(Value::as_str)
}

fn canonical_collection_errors<'a, Page>(
    collection: &'a McpServerCollection<Page>,
    meta: impl Fn(&'a Page) -> Option<&'a rmcp::model::MetaObject>,
) -> Vec<Value> {
    // The live collector normally mirrors page errors in collection.errors.
    // Merge independently-provided metadata too, without displaying it twice.
    let mut errors: BTreeSet<_> = collection
        .errors
        .iter()
        .map(|error| (error.server.as_str(), error.message.as_str()))
        .collect();
    for (server, page) in &collection.results {
        if let Some(message) = collection_page_error(meta(page)) {
            errors.insert((server.as_str(), message));
        }
    }
    errors
        .into_iter()
        .map(|(server, message)| serde_json::json!({"server": server, "message": message}))
        .collect()
}

fn add_all_servers_failed(canonical: &mut Value, action: &str, results_empty: bool) {
    if results_empty
        && canonical["errors"]
            .as_array()
            .is_some_and(|errors| !errors.is_empty())
    {
        canonical["error"] = Value::from(format!("Failed to {action} from every selected server"));
    }
}

fn canonical_single_list_resources(
    server: &str,
    result: &ListResourcesResult,
) -> Result<Value, FunctionCallError> {
    let resources = result
        .resources
        .iter()
        .map(|resource| serialize_value_with_server(server, resource))
        .collect::<Result<Vec<_>, _>>()?;
    let mut canonical = serde_json::json!({
        "server": server,
        "resources": resources,
        "nextCursor": result.next_cursor,
    });
    if let Some(message) = collection_page_error(result.meta.as_ref()) {
        canonical["errors"] = serde_json::json!([{"server": server, "message": message}]);
    }
    Ok(canonical)
}

fn canonical_all_list_resources(
    collection: &McpServerCollection<ListResourcesResult>,
) -> Result<Value, FunctionCallError> {
    let mut entries = collection.results.iter().collect::<Vec<_>>();
    entries.sort_by(|a, b| a.0.cmp(b.0));
    let mut resources = Vec::new();
    let mut next_cursors = BTreeMap::new();
    for (server, page) in entries {
        for resource in &page.resources {
            resources.push(serialize_value_with_server(server, resource)?);
        }
        if let Some(cursor) = &page.next_cursor {
            next_cursors.insert(server.clone(), cursor.clone());
        }
    }
    let errors = canonical_collection_errors(collection, |page| page.meta.as_ref());
    let mut canonical = serde_json::json!({
        "resources": resources,
        "nextCursors": next_cursors,
        "errors": errors,
    });
    add_all_servers_failed(
        &mut canonical,
        "list MCP resources",
        collection.results.is_empty(),
    );
    Ok(canonical)
}

fn canonical_single_list_resource_templates(
    server: &str,
    result: &ListResourceTemplatesResult,
) -> Result<Value, FunctionCallError> {
    let resource_templates = result
        .resource_templates
        .iter()
        .map(|template| serialize_value_with_server(server, template))
        .collect::<Result<Vec<_>, _>>()?;
    let mut canonical = serde_json::json!({
        "server": server,
        "resourceTemplates": resource_templates,
        "nextCursor": result.next_cursor,
    });
    if let Some(message) = collection_page_error(result.meta.as_ref()) {
        canonical["errors"] = serde_json::json!([{"server": server, "message": message}]);
    }
    Ok(canonical)
}

fn canonical_all_list_resource_templates(
    collection: &McpServerCollection<ListResourceTemplatesResult>,
) -> Result<Value, FunctionCallError> {
    let mut entries = collection.results.iter().collect::<Vec<_>>();
    entries.sort_by(|a, b| a.0.cmp(b.0));
    let mut resource_templates = Vec::new();
    let mut next_cursors = BTreeMap::new();
    for (server, page) in entries {
        for template in &page.resource_templates {
            resource_templates.push(serialize_value_with_server(server, template)?);
        }
        if let Some(cursor) = &page.next_cursor {
            next_cursors.insert(server.clone(), cursor.clone());
        }
    }
    let errors = canonical_collection_errors(collection, |page| page.meta.as_ref());
    let mut canonical = serde_json::json!({
        "resourceTemplates": resource_templates,
        "nextCursors": next_cursors,
        "errors": errors,
    });
    add_all_servers_failed(
        &mut canonical,
        "list MCP resource templates",
        collection.results.is_empty(),
    );
    Ok(canonical)
}

fn canonical_read_resource(
    server: &str,
    uri: &str,
    result: &ReadResourceResult,
) -> Result<Value, FunctionCallError> {
    let mut canonical = serialize_value_with_server(server, result)?;
    canonical["uri"] = Value::from(uri);
    Ok(canonical)
}

fn serialize_value_with_server<T: Serialize>(
    server: &str,
    value: &T,
) -> Result<Value, FunctionCallError> {
    let mut value = serde_json::to_value(value).map_err(resource_serialization_error)?;
    let Value::Object(object) = &mut value else {
        return Err(FunctionCallError::RespondToModel(
            "failed to serialize MCP resource response: expected an object".to_string(),
        ));
    };
    object.insert("server".to_string(), Value::String(server.to_string()));
    Ok(value)
}

fn resource_serialization_error(err: serde_json::Error) -> FunctionCallError {
    FunctionCallError::RespondToModel(format!("failed to serialize MCP resource response: {err}"))
}

fn parse_arguments(raw_args: &str) -> Result<Option<Value>, FunctionCallError> {
    if raw_args.trim().is_empty() {
        Ok(None)
    } else {
        let value: Value = serde_json::from_str(raw_args).map_err(|err| {
            settled_recovery_failure(FunctionCallError::RespondToModel(format!(
                "failed to parse function arguments: {err}"
            )))
        })?;
        if value.is_null() {
            Ok(None)
        } else {
            Ok(Some(value))
        }
    }
}

fn parse_args<T>(arguments: Option<Value>) -> Result<T, FunctionCallError>
where
    T: DeserializeOwned,
{
    match arguments {
        Some(value) => serde_json::from_value(value).map_err(|err| {
            settled_recovery_failure(FunctionCallError::RespondToModel(format!(
                "failed to parse function arguments: {err}"
            )))
        }),
        None => Err(settled_recovery_failure(FunctionCallError::RespondToModel(
            "failed to parse function arguments: expected value".to_string(),
        ))),
    }
}

fn parse_args_with_default<T>(arguments: Option<Value>) -> Result<T, FunctionCallError>
where
    T: DeserializeOwned + Default,
{
    match arguments {
        Some(value) => parse_args(Some(value)),
        None => Ok(T::default()),
    }
}

