//! Owns saving a generated image on the host.

use std::io;
use std::time::Duration;

use codex_exec_server::CreateDirectoryOptions;
use codex_exec_server::ExecutorFileSystem;
use codex_tool_artifacts::image_generation_artifact_path;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_path_uri::PathUri;

use super::ImagePhase;
use super::bounded_image_phase;

pub(super) const IMAGE_SAVE_TIMEOUT: Duration = Duration::from_secs(30);

const IMAGE_SAVED: &str =
    "The generated image was saved on the local filesystem. If the saved path is not readable, use conversation-image selection for subsequent edits.";
const IMAGE_SAVE_FAILED: &str =
    "The image was generated successfully, but saving it on the Codex host failed. The returned image remains available; use conversation-image selection to edit it without regenerating it.";
const IMAGE_SAVE_UNSETTLED: &str =
    "The image was generated, but the host save did not settle; no saved path was confirmed. The returned image remains available.";
const IMAGE_SAVING_NOT_CONFIGURED: &str =
    "The image was generated successfully. Local saving is not configured; the returned image remains available through conversation-image selection.";

pub(super) async fn persist_generated_image(
    fs: &dyn ExecutorFileSystem,
    save_root: Option<&AbsolutePathBuf>,
    thread_id: &str,
    call_id: &str,
    bytes: Vec<u8>,
) -> (Option<AbsolutePathBuf>, &'static str) {
    match save_root {
        Some(save_root) => {
            match bounded_image_phase(
                ImagePhase::Save,
                IMAGE_SAVE_TIMEOUT,
                save_image_generation_result(fs, save_root, thread_id, call_id, bytes),
            )
            .await
            {
                Ok(Ok(path)) => (
                    Some(path),
                    IMAGE_SAVED,
                ),
                Ok(Err(error)) => {
                    let output_path = image_generation_artifact_path(save_root, thread_id, call_id);
                    let output_dir = output_path.parent().unwrap_or_else(|| save_root.clone());
                    tracing::warn!(
                        target: super::LOG_TARGET, call_id = %call_id,
                        output_dir = %output_dir.display(),
                        "failed to save generated image: {error}"
                    );
                    (
                        None,
                        IMAGE_SAVE_FAILED,
                    )
                }
                Err(_) => {
                    tracing::warn!(target: super::LOG_TARGET, %call_id, "generated image save did not settle before its deadline");
                    (
                        None,
                        IMAGE_SAVE_UNSETTLED,
                    )
                }
            }
        }
        None => (
            None,
            IMAGE_SAVING_NOT_CONFIGURED,
        ),
    }
}

async fn save_image_generation_result(
    fs: &dyn ExecutorFileSystem,
    save_root: &AbsolutePathBuf,
    session_id: &str,
    call_id: &str,
    bytes: Vec<u8>,
) -> io::Result<AbsolutePathBuf> {
    let path = image_generation_artifact_path(save_root, session_id, call_id);
    if let Some(parent) = path.parent() {
        fs.create_directory(
            &PathUri::from_abs_path(&parent),
            CreateDirectoryOptions { recursive: true },
        )
        .await?;
    }
    fs.write_file(&PathUri::from_abs_path(&path), bytes)
        .await?;
    Ok(path)
}
