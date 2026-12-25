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
    /// A model-visible refusal of this operation. Refusal does not establish
    /// that the operation is required to finish the entire turn. Keep the
    /// distinction from execution failure structured through relay.
    #[error("{0}")]
    DeniedToModel(String),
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

    pub fn response_not_serialized(tool: &str, error: impl std::fmt::Display) -> Self {
        Self::Fatal(format!("failed to serialize {tool} response: {error}"))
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

    /// Preserve legacy diagnostics without guessing effect certainty from text.
    pub fn failure(&self) -> ToolFailure {
        match self {
            Self::Structured(failure) => (**failure).clone(),
            Self::RespondToModel(message) => ToolFailure::new(ToolFailureCode::Failed, message),
            Self::DeniedToModel(message) => {
                ToolFailure::new(ToolFailureCode::PermissionDenied, message)
            }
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
