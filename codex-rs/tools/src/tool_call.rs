use crate::FunctionCallError;
use crate::ToolName;
use crate::ToolPayload;
use codex_extension_items::ExtensionItem;
use codex_file_system::ExecutorFileSystem;
use codex_file_system::FileSystemSandboxContext;
use codex_protocol::models::ResponseItem;
use codex_utils_output_truncation::TruncationPolicy;
use codex_utils_path_uri::PathUri;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

/// Raw response history snapshot available when an extension tool is invoked.
#[derive(Clone, Debug, Default)]
pub struct ConversationHistory {
    items: Arc<Vec<ResponseItem>>,
}

impl ConversationHistory {
    pub fn new(items: Vec<ResponseItem>) -> Self {
        Self {
            items: Arc::new(items),
        }
    }

    /// Builds a history view without deep-cloning an existing immutable snapshot.
    pub fn from_shared_items(items: Arc<Vec<ResponseItem>>) -> Self {
        Self { items }
    }

    pub fn items(&self) -> &[ResponseItem] {
        &self.items
    }
}

/// Future returned when an extension tool emits a visible turn-item lifecycle event.
pub type TurnItemEmissionFuture<'a> = Pin<Box<dyn Future<Output = ()> + Send + 'a>>;

/// Host-provided capability for extension tools to emit visible turn items.
///
/// Implementations route lifecycle events through the host's normal item event
/// pipeline and client delivery.
pub trait TurnItemEmitter: Send + Sync {
    /// Emits the beginning of one visible turn item.
    fn emit_started<'a>(&'a self, item: ExtensionItem) -> TurnItemEmissionFuture<'a>;

    /// Emits one completed visible turn item.
    fn emit_completed<'a>(&'a self, item: ExtensionItem) -> TurnItemEmissionFuture<'a>;
}

/// Host-owned local executor observation for the sampling step.
#[derive(Clone)]
pub enum ToolEnvironment {
    Ready {
        /// Native cwd of the captured local executor, encoded as a file URI.
        cwd: PathUri,
        file_system: Arc<dyn ExecutorFileSystem>,
        file_system_sandbox_context: Box<FileSystemSandboxContext>,
    },
    Starting,
    Failed,
    Unavailable,
}

/// Turn-item emitter used when a caller does not expose visible item emission.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopTurnItemEmitter;

impl TurnItemEmitter for NoopTurnItemEmitter {
    fn emit_started<'a>(&'a self, _item: ExtensionItem) -> TurnItemEmissionFuture<'a> {
        Box::pin(std::future::ready(()))
    }

    fn emit_completed<'a>(&'a self, _item: ExtensionItem) -> TurnItemEmissionFuture<'a> {
        Box::pin(std::future::ready(()))
    }
}

/// Host-visible source for a model tool call.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ToolCallSource {
    /// The model invoked the tool directly.
    Direct,
    /// Code mode invoked the tool while executing a runtime cell.
    CodeMode {
        /// Runtime cell that issued the nested tool request.
        cell_id: String,
        /// Model-visible `functions.exec` call that owns the runtime cell.
        parent_call_id: Option<String>,
        /// Code-mode's per-cell tool invocation id.
        runtime_tool_call_id: String,
        /// Runtime wrapper deadline on this process's monotonic clock.
        nested_deadline: Option<std::time::Instant>,
    },
}

#[derive(Clone)]
pub struct ToolCall {
    pub turn_id: String,
    pub call_id: String,
    pub tool_name: ToolName,
    pub model: String,
    pub truncation_policy: TruncationPolicy,
    pub source: ToolCallSource,
    pub conversation_history: ConversationHistory,
    pub turn_item_emitter: Arc<dyn TurnItemEmitter>,
    pub cancellation_token: CancellationToken,
    pub local_environment: ToolEnvironment,
    pub payload: ToolPayload,
}

impl std::fmt::Debug for ToolCall {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ToolCall")
            .field("turn_id", &self.turn_id)
            .field("call_id", &self.call_id)
            .field("tool_name", &self.tool_name)
            .field("model", &self.model)
            .field("truncation_policy", &self.truncation_policy)
            .field("source", &self.source)
            .field(
                "history_item_count",
                &self.conversation_history.items().len(),
            )
            .field("turn_item_emitter", &"<host turn item emitter>")
            .field("cancelled", &self.cancellation_token.is_cancelled())
            .field(
                "local_environment",
                &match &self.local_environment {
                    ToolEnvironment::Ready { .. } => "ready",
                    ToolEnvironment::Starting => "starting",
                    ToolEnvironment::Failed => "failed",
                    ToolEnvironment::Unavailable => "unavailable",
                },
            )
            .field("payload", &self.payload)
            .finish()
    }
}

impl ToolCall {
    /// Returns the response-content budget, bounded by the tool's own size limit.
    ///
    /// Direct calls use the host's effective text-output allowance. Code Mode receives
    /// typed results without that truncation, so only the tool's limit applies.
    /// Callers must include serialization overhead when fitting a response to this budget.
    pub fn response_byte_budget(&self, max_response_bytes: usize) -> usize {
        match &self.source {
            ToolCallSource::Direct => {
                max_response_bytes.min((self.truncation_policy * 1.2).byte_budget())
            }
            ToolCallSource::CodeMode { .. } => max_response_bytes,
        }
    }

    pub fn function_arguments(&self) -> Result<&str, FunctionCallError> {
        match &self.payload {
            ToolPayload::Function { arguments } => Ok(arguments),
            _ => Err(FunctionCallError::Fatal(format!(
                "tool {} invoked with incompatible payload",
                self.tool_name
            ))),
        }
    }
}
