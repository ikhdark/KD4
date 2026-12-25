//! Owns hashing one opened source file without exposing its content.

use codex_protocol::tool_failure::ToolFailure;
use codex_protocol::tool_failure::ToolFailureCode;
use codex_utils_path_uri::PathUriParseError;
use serde_json::json;

use crate::FunctionCallError;
use crate::tools::context::ToolInvocation;
use crate::tools::handlers::wait_for_file::sharing_violation;
use crate::tools::handlers::wait_for_tool_environment;

pub(in crate::tools::handlers) fn is_sha256_hex(hash: &str) -> bool {
    hash.len() == 64 && hash.bytes().all(|byte| byte.is_ascii_hexdigit())
}

pub(in crate::tools::handlers) struct FileChecksum {
    pub(in crate::tools::handlers) path: String,
    pub(in crate::tools::handlers) environment_id: String,
    pub(in crate::tools::handlers) sha256: String,
    pub(in crate::tools::handlers) bytes_hashed: u64,
    pub(in crate::tools::handlers) source_identity: String,
    pub(in crate::tools::handlers) text_diagnostics: Option<codex_file_system::TextDiagnostics>,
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
    UnsupportedBackend,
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
                    "a regular file path resolvable in the selected execution environment",
                    "Supply an absolute or resolvable cwd-relative file path.",
                ));
            }
            ChecksumFailureReason::AccessDenied => ToolFailureCode::PermissionDenied,
            ChecksumFailureReason::Cancelled => ToolFailureCode::Cancelled,
            ChecksumFailureReason::SourceChangedDuringCheck => ToolFailureCode::StaleInput,
            ChecksumFailureReason::EnvironmentUnavailable
            | ChecksumFailureReason::SourceUnavailable
            | ChecksumFailureReason::UnsupportedBackend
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
    stream_source(invocation, path, false).await
}

pub(in crate::tools::handlers) async fn stream_source(
    invocation: &ToolInvocation,
    path: &str,
    include_text_diagnostics: bool,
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
            message: "checksum_file requires a selected execution environment".into(),
        })?;
    let path = environment.cwd().join(path).map_err(|error| {
        // The resolver can reject the selected cwd as well as the supplied path.
        if matches!(&error, PathUriParseError::InvalidFileUriPath { path: rejected } if rejected == path) {
            ChecksumFailure {
                reason: ChecksumFailureReason::InvalidPath,
                message: "path cannot be resolved in the selected execution environment".into(),
            }
        } else {
            ChecksumFailure {
                reason: ChecksumFailureReason::SourceUnavailable,
                message: error.to_string(),
            }
        }
    })?;
    let sandbox = codex_file_system::FileSystemSandboxContext::default();
    let filesystem = environment.environment.get_filesystem();
    let cancelled = || ChecksumFailure {
        reason: ChecksumFailureReason::Cancelled,
        message: "checksum_file cancelled; no digest returned".into(),
    };
    // One backend operation streams one opened object; a sandboxed or remote
    // backend hashes every byte within a single helper launch or request.
    let digest = tokio::select! {
        biased;
        _ = invocation.cancellation_token.cancelled() => return Err(cancelled()),
        result = filesystem.checksum_file(&path, include_text_diagnostics, Some(&sandbox)) => result,
    }
    .map_err(|err| ChecksumFailure {
        reason: match err.kind() {
            std::io::ErrorKind::PermissionDenied => ChecksumFailureReason::AccessDenied,
            // Windows sharing/lock violations deny this read even
            // though std::io does not classify them PermissionDenied.
            _ if sharing_violation(&err) => ChecksumFailureReason::AccessDenied,
            std::io::ErrorKind::NotFound => ChecksumFailureReason::SourceUnavailable,
            std::io::ErrorKind::Unsupported => ChecksumFailureReason::UnsupportedBackend,
            _ => ChecksumFailureReason::IoFailure,
        },
        message: format!(
            "unable to checksum {}: {err}; no digest returned",
            path.inferred_native_path_string()
        ),
    })?
    // The backend reports a change or replacement as a typed absence.
    .ok_or_else(|| ChecksumFailure {
        reason: ChecksumFailureReason::SourceChangedDuringCheck,
        message: "file revision changed during checksum acquisition; no digest returned".into(),
    })?;
    if invocation.cancellation_token.is_cancelled() {
        return Err(cancelled());
    }
    Ok(FileChecksum {
        path: path.inferred_native_path_string(),
        environment_id: environment.environment_id.clone(),
        sha256: digest.sha256,
        bytes_hashed: digest.file_bytes,
        source_identity: digest.revision,
        text_diagnostics: digest.text_diagnostics,
    })
}
