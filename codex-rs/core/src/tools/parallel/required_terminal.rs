//! Owns when a tool outcome fixes the outcome of the turn.

use codex_tools::ToolOutputOutcome;
use codex_tools::ToolOutputOutcomeContext;
use codex_tools::ToolOutputSkipDisposition;

use crate::FunctionCallError;
use crate::tools::router::ToolCall;

pub(in crate::tools::parallel) fn required_tool_terminal(
    call: &ToolCall,
    outcome_context: ToolOutputOutcomeContext,
    signal: Option<&serde_json::Value>,
) -> Option<RequiredToolTerminal> {
    let cause = required_tool_terminal_cause(outcome_context, signal)?;
    let message = required_tool_message(call, cause);
    // A cell stopped by a nested tool names that tool and its reason. The cell's
    // own name would tell the recipient nothing about what actually blocked it.
    let message = match signal
        .and_then(|signal| signal.get("nested_terminal_reason"))
        .and_then(serde_json::Value::as_str)
    {
        Some(reason) => format!("{message}: {reason}"),
        None => message,
    };
    Some(RequiredToolTerminal {
        call_id: call.call_id.clone(),
        cause,
        message,
    })
}

pub(in crate::tools::parallel) fn required_tool_message(call: &ToolCall, cause: RequiredToolTerminalCause) -> String {
    format!("required tool `{}` {}", call.tool_name, cause.label())
}

pub(crate) fn required_tool_terminal_cause(
    outcome_context: ToolOutputOutcomeContext,
    signal: Option<&serde_json::Value>,
) -> Option<RequiredToolTerminalCause> {
    if outcome_context.outcome == ToolOutputOutcome::Yielded {
        return None;
    }
    let signalled = signal
        .and_then(|value| value.get("outcome"))
        .and_then(serde_json::Value::as_str)
        .map(crate::session::turn_execution::SamplingToolOutcomeKind::from_signal);
    if signalled == Some(crate::session::turn_execution::SamplingToolOutcomeKind::Blocked) {
        return Some(RequiredToolTerminalCause::Blocked);
    }
    match outcome_context.outcome {
        ToolOutputOutcome::Skipped
            if outcome_context.skip_disposition
                == Some(ToolOutputSkipDisposition::BlockingRequiredOperation) =>
        {
            Some(RequiredToolTerminalCause::Blocked)
        }
        ToolOutputOutcome::Success
        | ToolOutputOutcome::Failure
        | ToolOutputOutcome::TimedOut
        | ToolOutputOutcome::Yielded
        | ToolOutputOutcome::Skipped => None,
    }
}

pub(crate) fn required_tool_error_terminal_cause(
    error: &FunctionCallError,
) -> Option<RequiredToolTerminalCause> {
    match error {
        // Refusal applies to this operation. Required-operation outcomes and
        // turn cancellation have their own explicit terminal paths.
        FunctionCallError::Structured(failure)
            if failure.code == codex_protocol::tool_failure::ToolFailureCode::RequiredOperationBlocked =>
        {
            Some(RequiredToolTerminalCause::Blocked)
        }
        FunctionCallError::Structured(_) | FunctionCallError::DeniedToModel(_)
        | FunctionCallError::RespondToModel(_) => None,
        FunctionCallError::RequiredOperationBlocked(_) => Some(RequiredToolTerminalCause::Blocked),
        FunctionCallError::Fatal(_) => Some(RequiredToolTerminalCause::Failure),
    }
}

/// Internal semantic reason a required model-issued tool fixes the turn's
/// outcome. This deliberately remains separate from the public completion
/// enum: transport completion and semantic success are independent contracts.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum RequiredToolTerminalCause {
    Blocked,
    Failure,
}

impl RequiredToolTerminalCause {
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::Blocked => "blocked",
            Self::Failure => "failed",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct RequiredToolTerminal {
    pub(crate) call_id: String,
    pub(crate) cause: RequiredToolTerminalCause,
    pub(crate) message: String,
}
