//! The inspect_code tools: questions about symbols of the local checkout, answered from its code graph.

mod arguments;
mod changes;
mod operations;
mod reported_once;
mod search_hint;
mod spec;
mod stack_frames;
mod stale_uses;
mod text_mentions;

use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;

use codex_tools::JsonToolOutput;
use codex_tools::ToolName;
use codex_tools::ToolSpec;

use crate::FunctionCallError;
use crate::tools::context::ToolInvocation;
use crate::tools::context::ToolPayload;
use crate::tools::handlers::function_arguments_required;
use crate::tools::handlers::git_inspection::prepare_git_read;
use crate::tools::registry::CoreToolRuntime;
use crate::tools::registry::ToolExecutor;
pub(crate) use reported_once::drop_rows_reported_as_undeclared;
pub(crate) use search_hint::WAIT as DECLARATIONS_WAIT;
pub(crate) use search_hint::declarations;
pub(crate) use stack_frames::stack_frames;
pub(crate) use stale_uses::CHANGED_DECLARATIONS;
pub(crate) use stale_uses::STALE_USES;
pub(crate) use stale_uses::WITHOUT_USES;
pub(crate) use stale_uses::stale_use_diagnostics;

/// A checkout that nobody asks about for this long gives its memory back.
const KEPT_WHILE_IDLE: Duration = Duration::from_secs(20 * 60);

/// What one tool of the group answers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Operation {
    Usages,
    Outline,
    Paths,
    Impact,
    Flow,
    Dependencies,
    Unused,
    Runs,
}

impl Operation {
    pub(crate) const ALL: [Self; 8] = [
        Self::Usages,
        Self::Outline,
        Self::Paths,
        Self::Impact,
        Self::Flow,
        Self::Dependencies,
        Self::Unused,
        Self::Runs,
    ];

    /// The runtime name; models call the group `inspect_code` with the operation.
    pub(crate) const fn runtime_name(self) -> &'static str {
        match self {
            Self::Usages => "code_usages",
            Self::Outline => "code_outline",
            Self::Paths => "code_paths",
            Self::Impact => "code_impact",
            Self::Flow => "code_flow",
            Self::Dependencies => "code_dependencies",
            Self::Unused => "code_unused",
            Self::Runs => "code_runs",
        }
    }

    const fn label(self) -> &'static str {
        match self {
            Self::Usages => "inspect_code/usages",
            Self::Outline => "inspect_code/outline",
            Self::Paths => "inspect_code/paths",
            Self::Impact => "inspect_code/impact",
            Self::Flow => "inspect_code/flow",
            Self::Dependencies => "inspect_code/dependencies",
            Self::Unused => "inspect_code/unused",
            Self::Runs => "inspect_code/runs",
        }
    }
}

pub(crate) struct CodeGraphHandler(pub(crate) Operation);

/// Stops the worker thread when the call is dropped or cancelled.
struct CancelOnDrop(Arc<AtomicBool>);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// Run index work off the async threads. A cancelled call keeps what was parsed.
async fn on_worker<T: Send + 'static>(
    work: impl FnOnce(&AtomicBool) -> T + Send + 'static,
) -> Result<T, String> {
    let cancelled = Arc::new(AtomicBool::new(false));
    let _cancel = CancelOnDrop(Arc::clone(&cancelled));
    // Before the wait: a call that is dropped leaves an index behind too.
    release_when_idle();
    tokio::task::spawn_blocking(move || work(&cancelled)).await.map_err(|error| error.to_string())
}

fn cancelled(label: &str) -> String {
    format!("{label} was cancelled; it writes nothing")
}

/// One timer at a time; it ends once every index is released.
fn release_when_idle() {
    static WAITING: AtomicBool = AtomicBool::new(false);
    if WAITING.swap(true, Ordering::AcqRel) {
        return;
    }
    tokio::spawn(async {
        loop {
            tokio::time::sleep(KEPT_WHILE_IDLE).await;
            if codex_code_graph::index::release_idle(KEPT_WHILE_IDLE) == 0 {
                WAITING.store(false, Ordering::Release);
                break;
            }
        }
    });
}

impl ToolExecutor<ToolInvocation> for CodeGraphHandler {
    fn tool_name(&self) -> ToolName {
        ToolName::plain(self.0.runtime_name())
    }

    fn supports_parallel_tool_calls(&self) -> bool {
        true
    }

    fn spec(&self) -> ToolSpec {
        spec::create(self.0)
    }

    fn handle(&self, invocation: ToolInvocation) -> codex_tools::ToolExecutorFuture<'_> {
        let operation = self.0;
        let answered = async move {
            let label = operation.label();
            let ToolPayload::Function { ref arguments } = invocation.payload else {
                return Err(FunctionCallError::RespondToModel(function_arguments_required(label)));
            };
            let question = operations::parse(operation, arguments)?;
            let cwd = prepare_git_read(&invocation, label).await?;
            let output = tokio::select! {
                _ = invocation.cancellation_token.cancelled() => {
                    return Err(FunctionCallError::RespondToModel(cancelled(label)));
                }
                result = operations::answer(question, cwd) => result.map_err(FunctionCallError::RespondToModel)?,
            };
            crate::tools::context::deliver_exact_or_retain(JsonToolOutput::new(output), &invocation).await
        };
        // Reading source leaves no effects.
        Box::pin(async move { answered.await.map_err(super::read_tool_output::settled_recovery_failure) })
    }
}

impl CoreToolRuntime for CodeGraphHandler {
    fn cancellation_cleanup_policy(&self) -> crate::tools::registry::ToolCleanupPolicy {
        crate::tools::registry::ToolCleanupPolicy::InterruptibleRead
    }
}
