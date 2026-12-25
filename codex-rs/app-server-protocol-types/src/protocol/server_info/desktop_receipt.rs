//! Owns the receipt file that lets the desktop identify its app-server process.

use std::path::PathBuf;

use serde::Deserialize;
use serde::Serialize;

pub const DESKTOP_CLIENT_NAME: &str = "codex_desktop";

pub const DESKTOP_RUNTIME_RECEIPT_RELATIVE_PATH: &str = "runtime/desktop-app-server-runtime.json";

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
    #[serde(default)]
    pub process_rpc_transport: Option<String>,
    #[serde(default)]
    pub connection_id: Option<u64>,
    #[serde(default)]
    pub enabled_features: Vec<String>,
    /// Windows stdio snapshot; consumers must recheck the live pipe endpoints.
    #[serde(default)]
    pub stdio_peer: Option<DesktopStdioPeer>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_diagnostics: Option<DesktopNativeDiagnostics>,
    pub build_version: String,
    pub build_commit: String,
    pub build_dirty: String,
    pub build_profile: String,
    pub build_built: String,
    #[serde(default)]
    pub published_executable_sha256: Option<String>,
    #[serde(default)]
    pub published_build_match: Option<bool>,
    #[serde(default)]
    pub expected_codex_home: Option<PathBuf>,
    #[serde(default)]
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
