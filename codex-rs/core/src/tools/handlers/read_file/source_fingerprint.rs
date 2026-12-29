//! Owns re-observing the identity of a source that was read earlier.

use crate::tools::handlers::parse_arguments;
use crate::tools::handlers::read_file::MAX_FILE_BYTES;
use crate::tools::handlers::read_file::ReadFileArgs;

/// Recheck the URI before reading. An absent opened identity cannot certify
/// the underlying object for disclosure.
pub(crate) async fn current_source_bytes(
    environment: Option<&crate::session::turn_context::TurnEnvironment>,
    requested: &str,
    expected_uri: &str,
    bind_opened: bool,
    max_bytes: usize,
) -> std::io::Result<Option<(Vec<u8>, Option<std::path::PathBuf>)>> {
    let environment = environment
        .ok_or_else(|| std::io::Error::other("no execution environment"))?;
    let path = environment.cwd().join(requested).map_err(std::io::Error::other)?;
    if path.to_string() != expected_uri {
        return Err(std::io::Error::other("source path changed"));
    }
    let fs = environment.environment.get_filesystem();
    let limit = max_bytes.min(MAX_FILE_BYTES);
    if bind_opened {
        fs.read_file_bounded_with_source(&path, limit).await
    } else {
        Ok(fs.read_file_bounded(&path, limit).await?
            .map(|bytes| (bytes, None)))
    }
}

/// Reacquire a bounded named identity through the same authorized file owner.
pub(crate) async fn current_file_fingerprint(
    step: &crate::session::step_context::StepContext,
    arguments: &str,
    expected_source: Option<&std::path::Path>,
) -> Option<(String, u64)> {
    let Ok(args) = parse_arguments::<ReadFileArgs>(arguments) else {
        return None;
    };
    if crate::tools::handlers::read_file::is_host_locator(&args.path) || args.encoding.is_some() {
        return None;
    }
    let environment = step.environments.primary()?;
    let Ok(path) = environment.cwd().join(&args.path) else {
        return None;
    };
    let fs = environment.environment.get_filesystem();
    let bytes = if let Some(expected) = expected_source {
        let (bytes, source) = fs.read_file_bounded_with_source(&path, MAX_FILE_BYTES)
            .await.ok()??;
        if source.as_deref() != Some(expected) { return None; }
        bytes
    } else {
        fs.read_file_bounded(&path, MAX_FILE_BYTES).await.ok()??
    };
    tokio::task::spawn_blocking(move || (crate::tool_history::sha256(&bytes), bytes.len() as u64))
        .await.ok()
}
