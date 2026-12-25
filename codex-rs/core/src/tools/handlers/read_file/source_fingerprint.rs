//! Owns re-observing the identity of a source that was read earlier.

use crate::tools::handlers::parse_arguments;
use crate::tools::handlers::read_file::MAX_FILE_BYTES;
use crate::tools::handlers::read_file::ReadFileArgs;

/// A fresh observation of the exact URI in the current primary environment.
pub(crate) async fn obligation_source_fingerprint(
    environment: Option<&crate::session::turn_context::TurnEnvironment>,
    requested: &str,
    expected_environment: &str,
    expected_uri: &str,
) -> std::io::Result<Option<String>> {
    let observation = obligation_source_bytes(
        environment, requested, expected_environment, expected_uri, false, MAX_FILE_BYTES,
    ).await?;
    if let Some((bytes, _)) = observation {
        return tokio::task::spawn_blocking(move || Some(crate::tool_history::sha256(&bytes)))
            .await.map_err(std::io::Error::other);
    }
    Ok(None)
}

/// Recheck the same environment and URI before reading. An absent opened
/// identity cannot certify the underlying object for disclosure.
pub(crate) async fn obligation_source_bytes(
    environment: Option<&crate::session::turn_context::TurnEnvironment>,
    requested: &str,
    expected_environment: &str,
    expected_uri: &str,
    bind_opened: bool,
    max_bytes: usize,
) -> std::io::Result<Option<(Vec<u8>, Option<std::path::PathBuf>)>> {
    if codex_sandboxing::retrieval_fixture().is_some() {
        return Ok(None);
    }
    let environment = environment.filter(|env| env.environment_id == expected_environment)
        .ok_or_else(|| std::io::Error::other("source environment changed or is unavailable"))?;
    let path = environment.cwd().join(requested).map_err(std::io::Error::other)?;
    if path.to_string() != expected_uri {
        return Err(std::io::Error::other("source path changed"));
    }
    let sandbox = codex_file_system::FileSystemSandboxContext::default();
    let fs = environment.environment.get_filesystem();
    let limit = max_bytes.min(MAX_FILE_BYTES);
    if bind_opened {
        fs.read_file_bounded_with_source(&path, limit, Some(&sandbox)).await
    } else {
        Ok(fs.read_file_bounded(&path, limit, Some(&sandbox)).await?
            .map(|bytes| (bytes, None)))
    }
}

/// Reacquire a bounded named identity through the same authorized file owner.
pub(crate) async fn current_file_fingerprint(
    step: &crate::session::step_context::StepContext,
    arguments: &str,
    expected_source: Option<&std::path::Path>,
) -> Option<(String, u64)> {
    if codex_sandboxing::retrieval_fixture().is_some() {
        return None;
    }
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
    let sandbox = codex_file_system::FileSystemSandboxContext::default();
    let fs = environment.environment.get_filesystem();
    let bytes = if let Some(expected) = expected_source {
        let (bytes, source) = fs.read_file_bounded_with_source(&path, MAX_FILE_BYTES, Some(&sandbox))
            .await.ok()??;
        if source.as_deref() != Some(expected) { return None; }
        bytes
    } else {
        fs.read_file_bounded(&path, MAX_FILE_BYTES, Some(&sandbox)).await.ok()??
    };
    tokio::task::spawn_blocking(move || (crate::tool_history::sha256(&bytes), bytes.len() as u64))
        .await.ok()
}
