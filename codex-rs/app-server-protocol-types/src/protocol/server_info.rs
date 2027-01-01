//! Server identity and capabilities advertised by initialize.

mod desktop_receipt;

use codex_utils_absolute_path::AbsolutePathBuf;
use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;
use ts_rs::TS;
pub use desktop_receipt::DESKTOP_CLIENT_NAME;
pub use desktop_receipt::is_desktop_client;
pub use desktop_receipt::DESKTOP_RUNTIME_RECEIPT_RELATIVE_PATH;
pub use desktop_receipt::DESKTOP_RUNTIME_RECEIPT_VERSION;
pub use desktop_receipt::DesktopNativeDiagnostics;
pub use desktop_receipt::DesktopNativeDiagnosticsState;
pub use desktop_receipt::DesktopRuntimeReceipt;
pub use desktop_receipt::DesktopStdioPeer;

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct ServerBuildInfo {
    pub version: String,
    pub commit: String,
    pub dirty: String,
    pub profile: String,
    pub built: String,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct ServerRuntimeInfo {
    pub executable_path: Option<AbsolutePathBuf>,
    pub install_method: String,
    pub package_layout: Option<ServerPackageLayout>,
    pub expected_local_binary_path: Option<AbsolutePathBuf>,
    pub local_binary_match: Option<bool>,
    pub warnings: Vec<ServerRuntimeWarning>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct ServerRuntimeWarning {
    pub code: String,
    pub message: String,
    pub action: Option<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct ServerPackageLayout {
    pub package_dir: AbsolutePathBuf,
    pub bin_dir: AbsolutePathBuf,
    pub resources_dir: Option<AbsolutePathBuf>,
    pub path_dir: Option<AbsolutePathBuf>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct ServerCapabilities {
    /// Effective feature keys enabled for this app-server process.
    pub enabled_features: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub diagnostics: Option<ServerDiagnosticCapabilities>,
    /// This connection can correlate thread settings updates by updateId.
    /// The client must still be subscribed to the target thread.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub thread_settings_update_correlation: Option<bool>,
    /// Supports cancelling an unclaimed turn/start by its original request ID
    /// on this connection. After the start is claimed, use its assigned turn ID.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub turn_start_cancellation: Option<bool>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct ServerDiagnosticCapabilities {
    pub schema_version: u32,
    pub client_output_method: String,
    pub output_lineage_version: u32,
    pub runtime_journal_available: bool,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct ServerLocalWatermark {
    pub version: String,
    pub label: String,
    pub detail: String,
}
