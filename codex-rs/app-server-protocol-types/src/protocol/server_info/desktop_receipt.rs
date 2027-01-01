//! Owns the receipt file that lets the desktop identify its app-server process.

use std::path::PathBuf;

use serde::Deserialize;
use serde::Serialize;

pub const DESKTOP_CLIENT_NAME: &str = "codex_desktop";

/// Whether a client calls itself Desktop. This is its own claim, not proof.
pub fn is_desktop_client(name: &str) -> bool {
    matches!(name, DESKTOP_CLIENT_NAME | "Codex Desktop")
}

pub const DESKTOP_RUNTIME_RECEIPT_RELATIVE_PATH: &str = "runtime/desktop-app-server-runtime.json";

pub const DESKTOP_RUNTIME_RECEIPT_VERSION: u32 = 3;

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DesktopRuntimeReceipt {
    pub schema_version: u32,
    pub pid: u32,
    pub executable_path: PathBuf,
    pub executable_sha256: String,
    pub codex_home: PathBuf,
    pub client_name: String,
    /// Process startup transport class, not this connection's transport or GUI peer.
    pub process_rpc_transport: String,
    pub connection_id: u64,
    pub enabled_features: Vec<String>,
    /// Windows stdio snapshot; consumers must recheck the live pipe endpoints.
    pub stdio_peer: Option<DesktopStdioPeer>,
    pub native_diagnostics: DesktopNativeDiagnostics,
    pub build_version: String,
    pub build_commit: String,
    pub build_dirty: String,
    pub build_profile: String,
    pub build_built: String,
    pub published_executable_sha256: Option<String>,
    pub published_build_match: Option<bool>,
    pub expected_codex_home: Option<PathBuf>,
    pub codex_home_match: Option<bool>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DesktopNativeDiagnostics {
    pub requested: bool,
    pub state: DesktopNativeDiagnosticsState,
    pub directory: Option<PathBuf>,
    pub lanes: Vec<String>,
    pub clock_id: String,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum DesktopNativeDiagnosticsState {
    Disabled,
    Ready,
    Failed,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DesktopStdioPeer {
    pub backend_creation_time: u64,
    pub input_handle: u64,
    pub output_handle: u64,
    pub peer_pid: u32,
    pub peer_creation_time: u64,
}
