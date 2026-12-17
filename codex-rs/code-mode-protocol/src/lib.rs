mod cancellation;
mod description;
pub mod host;
mod output_projection;
mod response;
mod runtime;
mod session;
mod shared_clock;

pub use cancellation::CancellationCause;
pub use cancellation::CancellationCauseCell;
pub use cancellation::NestedCancellation;
pub use description::CODE_MODE_PRAGMA_PREFIX;
pub use description::CodeModeToolKind;
pub use description::EnabledToolMetadata;
pub use description::ToolDefinition;
pub use description::append_to_contract_core;
pub use description::augment_tool_definition;
pub use description::canonical_code_mode_identifier;
pub use description::contract_core;
pub use description::contract_section;
pub use description::contract_section_names;
pub use description::first_sentence;
pub use description::EXEC_REFERENCE_LOCATOR;
pub use description::build_exec_tool_description;
pub use description::build_wait_tool_description;
pub use description::exec_helper_index;
pub use description::is_code_mode_nested_tool;
pub use description::normalize_code_mode_identifier;
pub use description::parse_exec_source;
pub use description::render_code_mode_sample;
pub use description::render_code_mode_tool_bundle;
pub use description::render_json_schema_to_typescript;
pub use output_projection::model_visible_error_text;
pub use output_projection::model_visible_tool_result;
pub use output_projection::omit_first_attempt_history;
pub use output_projection::omit_first_failure_history;
pub use output_projection::printed_tool_result;
pub use output_projection::pack_evidence_sequence;

/// Marks the locally constructed MCP envelope. Its structuredContent schema is
/// an independent schema resource supplied by the server, including local refs.
pub const MCP_RESULT_SCHEMA_MARKER: &str = "x-codex-mcp-result";
pub use response::DEFAULT_IMAGE_DETAIL;
pub use response::FunctionCallOutputContentItem;
pub use response::ImageDetail;
pub use response::OutputAttribution;
pub use response::SearchRecord;
pub use response::SourceFrame;
pub use runtime::CodeModeNestedToolCall;
pub use runtime::DEFAULT_EXEC_YIELD_TIME_MS;
pub use runtime::DEFAULT_MAX_OUTPUT_TOKENS_PER_EXEC_CALL;
pub use runtime::DEFAULT_TOOL_TIMEOUT_MS;
pub use runtime::DEFAULT_WAIT_YIELD_TIME_MS;
pub use runtime::ExecuteRequest;
pub use runtime::MAX_NESTED_COMMAND_OUTPUT_TOKENS;
pub use runtime::MAX_OUTPUT_TOKENS_PER_EXEC_CALL;
pub use runtime::MAX_TOOL_TIMEOUT_MS;
pub use runtime::OWNER_HELD_DECISION_YIELD_TIME_MS;
pub use runtime::OWNER_HELD_STATE_CHANGE_YIELD_TIME_MS;
pub use runtime::OutputLoss;
pub use runtime::ReceiptRecovery;
pub use runtime::RuntimeResponse;
pub use runtime::WaitOutcome;
pub use runtime::WaitRequest;
pub use session::CellId;
pub use session::CodeModeSession;
pub use session::CodeModeSessionDelegate;
pub use session::CodeModeSessionProvider;
pub use session::CodeModeSessionProviderFuture;
pub use session::CodeModeSessionResultFuture;
pub use session::NoopCodeModeSessionDelegate;
pub use session::NotificationFuture;
pub use session::RUNTIME_REPLACED_NOTICE;
pub use session::StartedCell;
pub use session::ToolInvocationFuture;
pub use shared_clock::SharedMonotonicNanos;
pub use shared_clock::shared_monotonic_now;

pub const PUBLIC_TOOL_NAME: &str = "exec";
pub const WAIT_TOOL_NAME: &str = "wait";

/// Optional host capability for producer-attributed text response items.
pub const OUTPUT_ATTRIBUTION_CAPABILITY: &str = "output-attribution-v1";

/// Leave dispatch/transport time around a deadline owned by the invoked tool.
pub const NESTED_TOOL_TIMEOUT_GRACE_MS: u64 = 15_000;

pub fn tool_owned_timeout_with_grace(timeout_ms: u64) -> u64 {
    let extended = timeout_ms.saturating_add(NESTED_TOOL_TIMEOUT_GRACE_MS);
    if extended > MAX_TOOL_TIMEOUT_MS {
        // The tool still enforces its deadline. Do not substitute an earlier
        // wrapper cutoff when its wait exceeds the explicit wrapper option cap.
        0
    } else {
        extended.max(DEFAULT_TOOL_TIMEOUT_MS)
    }
}
