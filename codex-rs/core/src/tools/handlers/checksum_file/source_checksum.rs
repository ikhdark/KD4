//! Owns hashing one opened source file without exposing its content.

use codex_protocol::tool_failure::ToolFailure;
use codex_protocol::tool_failure::ToolFailureCode;
use codex_utils_path_uri::PathUriParseError;
use serde_json::json;

use crate::FunctionCallError;
use crate::tools::context::ToolInvocation;
use crate::tools::handlers::wait_for_file::sharing_violation;
use crate::tools::handlers::wait_for_tool_environment;
use crate::tools::handlers::environment_required;

const CORRECT_CHECKSUM_PATH: &str = "Supply an absolute or resolvable cwd-relative file path.";

pub(in crate::tools::handlers) struct FileChecksum {
    pub(in crate::tools::handlers) path: String,
    pub(in crate::tools::handlers) sha256: String,
    pub(in crate::tools::handlers) bytes_hashed: u64,
    pub(in crate::tools::handlers) source_identity: String,
}

pub(in crate::tools::handlers) struct ChecksumFailure {
    pub(in crate::tools::handlers) reason: ChecksumFailureReason,
    pub(in crate::tools::handlers) message: String,
}

#[derive(Clone, Copy, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(in crate::tools::handlers) enum ChecksumFailureReason {
    EnvironmentUnavailable,
    InvalidPath,
    SourceUnavailable,
    Cancelled,
    AccessDenied,
    IoFailure,
    SourceChangedDuringCheck,
}

impl ChecksumFailure {
    pub(super) fn into_tool_error(self) -> FunctionCallError {
        let code = match self.reason {
            ChecksumFailureReason::InvalidPath => {
                return FunctionCallError::structured(ToolFailure::invalid_field_refusal(
                    self.message,
                    "invalid_path",
                    "/path",
                    "a resolvable regular file path",
                    CORRECT_CHECKSUM_PATH,
                ));
            }
            ChecksumFailureReason::AccessDenied => ToolFailureCode::PermissionDenied,
            ChecksumFailureReason::Cancelled => ToolFailureCode::Cancelled,
            ChecksumFailureReason::SourceChangedDuringCheck => ToolFailureCode::StaleInput,
            ChecksumFailureReason::EnvironmentUnavailable
            | ChecksumFailureReason::SourceUnavailable
            | ChecksumFailureReason::IoFailure => ToolFailureCode::Failed,
        };
        let mut failure = ToolFailure::no_effects(code, self.message).with_completed_execution();
        failure.details = Some(json!({"checksum_failure_reason": self.reason}));
        FunctionCallError::structured(failure)
    }
}

/// The checksum and freshness tools share the same authorized, revision-guarded
/// streaming acquisition. No content, retention or inspection receipt escapes.
pub(in crate::tools::handlers) async fn checksum_source(
    invocation: &ToolInvocation,
    path: &str,
) -> Result<FileChecksum, ChecksumFailure> {
    let environments = &invocation.step_context.environments;
    let environment = wait_for_tool_environment(environments, &invocation.cancellation_token)
        .await
        .map_err(|failure| ChecksumFailure {
            reason: ChecksumFailureReason::EnvironmentUnavailable,
            message: failure.to_string(),
        })?
        .ok_or_else(|| ChecksumFailure {
            reason: ChecksumFailureReason::EnvironmentUnavailable,
            message: environment_required("inspect_files/checksum"),
        })?;
    let path = environment.cwd().join(path).map_err(|error| {
        // The resolver can reject the cwd as well as the supplied path.
        if matches!(&error, PathUriParseError::InvalidFileUriPath { path: rejected } if rejected == path) {
            ChecksumFailure {
                reason: ChecksumFailureReason::InvalidPath,
                message: "path cannot be resolved".into(),
            }
        } else {
            ChecksumFailure {
                reason: ChecksumFailureReason::SourceUnavailable,
                message: error.to_string(),
            }
        }
    })?;
    let filesystem = environment.environment.get_filesystem();
    let cancelled = || ChecksumFailure {
        reason: ChecksumFailureReason::Cancelled,
        message: "inspect_files/checksum cancelled; no digest returned".into(),
    };
    // One operation streams every byte of one opened object.
    let digest = tokio::select! {
        biased;
        _ = invocation.cancellation_token.cancelled() => return Err(cancelled()),
        result = filesystem.checksum_file(&path) => result,
    }
    .map_err(|err| ChecksumFailure {
        reason: match err.kind() {
            std::io::ErrorKind::PermissionDenied => ChecksumFailureReason::AccessDenied,
            // Windows sharing/lock violations deny this read even
            // though std::io does not classify them PermissionDenied.
            _ if sharing_violation(&err) => ChecksumFailureReason::AccessDenied,
            std::io::ErrorKind::NotFound => ChecksumFailureReason::SourceUnavailable,
            _ => ChecksumFailureReason::IoFailure,
        },
        message: format!(
            "unable to checksum {}: {err}; no digest returned",
            path.inferred_native_path_string()
        ),
    })?
    // The filesystem reports a change or replacement as a typed absence.
    .ok_or_else(|| ChecksumFailure {
        reason: ChecksumFailureReason::SourceChangedDuringCheck,
        message: "file revision changed during checksum acquisition; no digest returned".into(),
    })?;
    if invocation.cancellation_token.is_cancelled() {
        return Err(cancelled());
    }
    Ok(FileChecksum {
        path: path.inferred_native_path_string(),
        sha256: digest.sha256,
        bytes_hashed: digest.file_bytes,
        source_identity: digest.revision,
    })
}
