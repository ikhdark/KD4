//! Owns which file contents a patch may publish.

use codex_apply_patch::ApplyPatchAction;
use codex_exec_server::ExecutorFileSystem;
use codex_utils_path_uri::PathUri;

use crate::FunctionCallError;
use super::pinned_upstream::preserves_pinned_upstream;

pub(crate) fn publication_refusal(
    source: &PathUri, before: Option<&str>, destination: &PathUri, after: &str,
) -> Option<&'static str> {
    use codex_shell_command::validation::{source_authors_test, source_declares_test, ValidationPolicyClassification};
    let authored = match before {
        None => source_declares_test(destination.as_str(), after),
        Some(before) => source_authors_test(source.as_str(), before, destination.as_str(), after),
    };
    authored.then_some(ValidationPolicyClassification::TEST_CREATION_REFUSAL)
}

pub(in crate::tools::handlers) async fn refuse_test_creation(
    action: &ApplyPatchAction,
    fs: &dyn ExecutorFileSystem,
    sandbox: &codex_file_system::FileSystemSandboxContext,
) -> Result<(), FunctionCallError> {
    if let Err(reason) = action.check_publications(publication_refusal)
        && !preserves_pinned_upstream(action, fs, sandbox).await
    {
        return Err(FunctionCallError::RespondToModel(reason.into()));
    }
    Ok(())
}
