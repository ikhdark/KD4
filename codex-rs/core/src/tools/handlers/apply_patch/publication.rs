//! Owns which file contents a patch may publish.

use std::pin::Pin;

use codex_apply_patch::PublishedFile;
use codex_command_analysis::test_creation::SourceChange;
use codex_command_analysis::test_creation::test_creation_refusal;
use codex_protocol::tool_failure::ToolFailure;
use codex_protocol::tool_failure::ToolFailureCode;
use codex_utils_path_uri::PathUri;

use crate::FunctionCallError;

pub(crate) fn publication_refusal<'a>(
    workspace: &'a PathUri, files: Vec<PublishedFile<'a>>,
) -> Pin<Box<dyn Future<Output = Option<&'static str>> + Send + 'a>> {
    Box::pin(async move {
        let changes = files
            .into_iter()
            .map(|file| SourceChange { path: file.path.clone(), before: file.before, after: file.after })
            .collect::<Vec<_>>();
        test_creation_refusal(workspace, &changes).await
    })
}

/// The patch was refused before anything was written.
pub(super) fn refused_publication(reason: &'static str) -> FunctionCallError {
    FunctionCallError::structured(ToolFailure::handler_refusal(
        ToolFailureCode::PermissionDenied, reason, "patch_publication",
    ))
}
