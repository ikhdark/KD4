//! Owns the receipt file that tells Desktop which backend is running.

use std::io;
use std::path::Path;
use std::path::PathBuf;

use codex_app_server_protocol_types::DESKTOP_CLIENT_NAME;
use codex_app_server_protocol_types::DESKTOP_RUNTIME_RECEIPT_RELATIVE_PATH;
use codex_app_server_protocol_types::DesktopNativeDiagnostics;
use codex_app_server_protocol_types::DesktopNativeDiagnosticsState;
use codex_app_server_protocol_types::DesktopRuntimeReceipt;
#[cfg(windows)]
use codex_app_server_protocol_types::DesktopStdioPeer;
use codex_protocol::timing::observations;
use codex_utils_absolute_path as path_utils;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_build_info::BuildInfo;

use super::expected_local_binary_path;

pub(crate) fn write_desktop_runtime_receipt(
    codex_home: &Path,
    client_name: &str,
    process_rpc_transport: &str,
    connection_id: u64,
    enabled_features: Vec<String>,
) -> io::Result<Option<PathBuf>> {
    if !matches!(client_name, DESKTOP_CLIENT_NAME | "Codex Desktop") {
        return Ok(None);
    }
    let started = std::time::Instant::now();
    tracing::debug!(target: super::LOG_TARGET, "publishing Desktop runtime receipt");
    let executable_path = std::env::current_exe()?;
    let executable_sha256 = codex_utils_build_info::executable_sha256()
        .ok_or_else(|| io::Error::other("could not hash the running executable"))?
        .to_string();
    let build_info = BuildInfo::current();
    tracing::debug!(target: super::LOG_TARGET, elapsed_ms = started.elapsed().as_millis(), "hashed running Desktop backend");
    // This owner runs after readiness. Hash bytes rather than interpreting path
    // equality as evidence that the running build is the published build.
    let published = expected_local_binary_path();
    let (published_executable_sha256, published_build_match, expected_codex_home, codex_home_match) =
        published_identity(published.as_ref(), &executable_sha256, codex_home);
    let (requested, directory, lanes) = observations::startup_status();
    let state = if !requested {
        DesktopNativeDiagnosticsState::Disabled
    } else if lanes.contains(&"runtime") {
        DesktopNativeDiagnosticsState::Ready
    } else {
        DesktopNativeDiagnosticsState::Failed
    };
    let receipt = DesktopRuntimeReceipt {
        schema_version: 3,
        pid: std::process::id(),
        executable_path,
        executable_sha256,
        codex_home: codex_home.to_path_buf(),
        client_name: DESKTOP_CLIENT_NAME.to_string(),
        // A client-supplied name does not attest the GUI process, its creation
        // identity, or ownership of this connection. Consumers must not treat
        // this backend-only receipt as successful Desktop activation proof.
        process_rpc_transport: Some(process_rpc_transport.to_string()),
        connection_id: Some(connection_id),
        enabled_features,
        stdio_peer: desktop_stdio_peer(process_rpc_transport, connection_id),
        native_diagnostics: Some(DesktopNativeDiagnostics {
            requested,
            state,
            directory,
            lanes: lanes.into_iter().map(str::to_owned).collect(),
            clock_id: codex_protocol::timing::process_clock_domain_id().to_owned(),
        }),
        build_version: build_info.version.to_string(),
        build_commit: build_info.commit.to_string(),
        build_dirty: build_info.dirty.to_string(),
        build_profile: build_info.profile.to_string(),
        build_built: build_info.built.to_string(),
        published_executable_sha256,
        published_build_match,
        expected_codex_home,
        codex_home_match,
    };
    let contents = serde_json::to_string_pretty(&receipt).map_err(io::Error::other)?;
    let receipt_path = codex_home.join(DESKTOP_RUNTIME_RECEIPT_RELATIVE_PATH);
    codex_file_system::write_atomically(&receipt_path, &contents)?;
    tracing::debug!(target: super::LOG_TARGET, elapsed_ms = started.elapsed().as_millis(), "published Desktop runtime receipt");
    Ok(Some(receipt_path))
}

fn desktop_stdio_peer(
    transport: &str,
    connection_id: u64,
) -> Option<codex_app_server_protocol_types::DesktopStdioPeer> {
    // The stdio listener is opened before remote-control listeners and receives
    // connection zero. A process-wide stdio label alone must not attest a later
    // remote connection initialized with a Desktop client name.
    if transport != "stdio" || connection_id != 0 {
        return None;
    }
    #[cfg(windows)]
    {
        let peer = codex_utils_build_info::windows_process::stdio_peer()?;
        Some(DesktopStdioPeer {
            backend_creation_time: peer.backend_creation_time,
            input_handle: peer.input_handle,
            output_handle: peer.output_handle,
            peer_pid: peer.peer_pid,
            peer_creation_time: peer.peer_creation_time,
        })
    }
    #[cfg(not(windows))]
    {
        None
    }
}

fn published_identity(
    published: Option<&AbsolutePathBuf>,
    running_sha256: &str,
    codex_home: &Path,
) -> (Option<String>, Option<bool>, Option<PathBuf>, Option<bool>) {
    let hash = published.and_then(|path| codex_utils_build_info::file_sha256(path.as_path()).ok());
    let build_match = hash.as_ref().map(|hash| hash == running_sha256);
    let home = published
        .and_then(|path| path.as_path().parent())
        .filter(|parent| parent.file_name().is_some_and(|name| name == "bin"))
        .and_then(Path::parent)
        .map(Path::to_path_buf);
    let home_match = home
        .as_ref()
        .map(|expected| path_utils::paths_match_after_normalization(codex_home, expected));
    (hash, build_match, home, home_match)
}
