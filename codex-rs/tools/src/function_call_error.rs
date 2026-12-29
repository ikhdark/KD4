use codex_protocol::tool_failure::ToolFailure;
use codex_protocol::tool_failure::ToolFailureCode;
use thiserror::Error;

/// Error returned while executing a model-visible tool invocation.
#[derive(Debug, Error, PartialEq)]
pub enum FunctionCallError {
    #[error("{0}")]
    Structured(Box<ToolFailure>),
    #[error("{0}")]
    RespondToModel(String),
    /// A required operation was refused before it started, for example because
    /// its assignment was revoked. Unlike call-local denial, this is terminal.
    #[error("{0}")]
    RequiredOperationBlocked(String),
    #[error("Fatal error: {0}")]
    Fatal(String),
}

impl FunctionCallError {
    pub fn structured(failure: ToolFailure) -> Self {
        Self::Structured(Box::new(failure))
    }

    /// A pre-execution denial whose decision owner and scope are known.
    pub fn permission_denied_before_execution(
        message: impl Into<String>,
        source: &'static str,
        scope: &'static str,
    ) -> Self {
        let mut failure = ToolFailure::no_effects(ToolFailureCode::PermissionDenied, message);
        failure.details = Some(serde_json::json!({
            "permission_denial": {"source": source, "scope": scope},
        }));
        Self::structured(failure)
    }

    /// A cancellation that came before anything of the call ran.
    pub fn cancelled_before_execution(message: &str) -> Self {
        Self::structured(ToolFailure::no_effects(ToolFailureCode::Cancelled, message))
    }

    /// Text alone never settles whether the call had effects.
    pub fn failure(&self) -> ToolFailure {
        match self {
            Self::Structured(failure) => (**failure).clone(),
            Self::RespondToModel(message) => ToolFailure::new(ToolFailureCode::Failed, message),
            Self::RequiredOperationBlocked(message) => {
                ToolFailure::no_effects(ToolFailureCode::RequiredOperationBlocked, message)
            }
            Self::Fatal(message) => ToolFailure::new(ToolFailureCode::UncertainEffects, message),
        }
    }

    pub fn model_message(&self) -> String {
        match self {
            Self::Structured(failure) => failure.model_message(),
            _ => self.failure().model_message(),
        }
    }
}
