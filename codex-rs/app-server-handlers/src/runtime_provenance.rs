//! The runtime information reported to clients, with the expected local binary path.

mod desktop_receipt;
mod startup_admission;

use std::path::PathBuf;

use codex_app_server_protocol_types::ServerNotification;
use codex_app_server_protocol_types::ServerPackageLayout;
use codex_app_server_protocol_types::ServerRuntimeInfo;
use codex_app_server_protocol_types::ServerRuntimeWarning;
use codex_app_server_protocol_types::WarningNotification;
use codex_install_context::CodexPackageLayout;
use codex_install_context::InstallContext;
use codex_install_context::InstallMethod;
use codex_utils_absolute_path as path_utils;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_build_info::BuildInfo;
pub use startup_admission::NativeCaptureAdmission;
pub use startup_admission::record_native_capture_admission;
pub(crate) use desktop_receipt::write_desktop_runtime_receipt;

// Child modules log under this module's path, so existing log filters keep matching.
const LOG_TARGET: &str = module_path!();

const LOCAL_PUBLISH_DIR_ENV: &str = "CODEX_LOCAL_PUBLISH_DIR";
const LOCAL_CLI_PATH_ENV: &str = "CODEX_CLI_PATH";
const ACTION_PUBLISH_LOCAL_CODEX: &str = "publishLocalCodex";
const ACTION_RESTART_CODEX_DESKTOP: &str = "restartCodexDesktop";
const EXPECTED_LOCAL_BINARY_MISSING_CODE: &str = "expectedLocalBinaryMissing";
const RUNNING_BINARY_MISMATCH_CODE: &str = "runningBinaryMismatch";
const INSTALL_DISCOVERY_WARNING_CODE: &str = "installDiscoveryIncomplete";

/// Says that the desktop does not run the published program. No client reads the
/// warnings in the runtime information, and only the user can act on these two.
pub(crate) fn published_binary_notices() -> Vec<ServerNotification> {
    current()
        .warnings
        .into_iter()
        .filter_map(|warning| {
            let step = match warning.code.as_str() {
                RUNNING_BINARY_MISMATCH_CODE => "Restart Codex desktop to run the published one.",
                EXPECTED_LOCAL_BINARY_MISSING_CODE => "Publish it again.",
                _ => return None,
            };
            Some(ServerNotification::Warning(WarningNotification {
                thread_id: None,
                message: format!("{} {step}", warning.message),
            }))
        })
        .collect()
}

pub(crate) fn current() -> ServerRuntimeInfo {
    let build_info = BuildInfo::current();
    let executable_path = current_executable_path();
    let install_context = InstallContext::current();
    let expected_local_binary_path = expected_local_binary_path();
    let local_binary_match = executable_path
        .as_ref()
        .zip(expected_local_binary_path.as_ref())
        .map(|(actual, expected)| {
            path_utils::paths_match_after_normalization(actual.as_path(), expected.as_path())
        });

    let mut warnings = local_binary_warnings(
        executable_path.as_ref(),
        expected_local_binary_path.as_ref(),
        local_binary_match,
    );
    warnings.extend(build_warnings(
        build_info,
        expected_local_binary_path.is_some(),
    ));
    warnings.extend(InstallContext::current_discovery_issues().iter().map(|issue| {
        ServerRuntimeWarning {
            code: INSTALL_DISCOVERY_WARNING_CODE.to_string(),
            message: issue.to_string(),
            action: None,
        }
    }));

    ServerRuntimeInfo {
        executable_path,
        install_method: install_method_label(&install_context.method).to_string(),
        package_layout: install_context
            .package_layout
            .as_ref()
            .map(package_layout_info),
        expected_local_binary_path,
        local_binary_match,
        warnings,
    }
}

fn current_executable_path() -> Option<AbsolutePathBuf> {
    std::env::current_exe()
        .ok()
        .and_then(|path| AbsolutePathBuf::from_absolute_path(path).ok())
}

fn expected_local_binary_path() -> Option<AbsolutePathBuf> {
    let local_cli_path = std::env::var_os(LOCAL_CLI_PATH_ENV)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from);
    let local_publish_dir = std::env::var_os(LOCAL_PUBLISH_DIR_ENV)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from);
    let default_home = std::env::var_os("USERPROFILE")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from);

    if let Some(path) =
        local_cli_path.and_then(|path| AbsolutePathBuf::from_absolute_path(path).ok())
    {
        return Some(path);
    }

    let install_dir = match local_publish_dir {
        Some(path) => path,
        None => default_home?.join("Desktop").join("LOCAL-KD").join("bin"),
    };
    AbsolutePathBuf::from_absolute_path(install_dir.join("codex.exe")).ok()
}

fn package_layout_info(layout: &CodexPackageLayout) -> ServerPackageLayout {
    ServerPackageLayout {
        package_dir: layout.package_dir.clone(),
        bin_dir: layout.bin_dir.clone(),
        resources_dir: layout.resources_dir.clone(),
        path_dir: layout.path_dir.clone(),
    }
}

fn install_method_label(method: &InstallMethod) -> &'static str {
    match method {
        InstallMethod::Standalone { .. } => "standalone-windows",
        InstallMethod::Npm => "npm",
        InstallMethod::Bun => "bun",
        InstallMethod::Pnpm => "pnpm",
        InstallMethod::Other => "other",
    }
}

fn local_binary_warnings(
    executable_path: Option<&AbsolutePathBuf>,
    expected_local_binary_path: Option<&AbsolutePathBuf>,
    local_binary_match: Option<bool>,
) -> Vec<ServerRuntimeWarning> {
    let Some(expected) = expected_local_binary_path else {
        return Vec::new();
    };

    let mut warnings = Vec::new();
    if !expected.is_file() {
        warnings.push(ServerRuntimeWarning {
            code: EXPECTED_LOCAL_BINARY_MISSING_CODE.to_string(),
            message: format!(
                "Expected local Codex binary is missing at {}.",
                expected.display()
            ),
            action: Some(ACTION_PUBLISH_LOCAL_CODEX.to_string()),
        });
    }

    match (executable_path, local_binary_match) {
        (Some(actual), Some(false)) => warnings.push(ServerRuntimeWarning {
            code: RUNNING_BINARY_MISMATCH_CODE.to_string(),
            message: format!(
                "Running app-server executable {} does not match expected local Codex binary {}.",
                actual.display(),
                expected.display()
            ),
            action: Some(ACTION_RESTART_CODEX_DESKTOP.to_string()),
        }),
        (None, _) => warnings.push(ServerRuntimeWarning {
            code: "runningBinaryUnknown".to_string(),
            message: format!(
                "Could not resolve the running app-server executable; expected local Codex binary is {}.",
                expected.display()
            ),
            action: Some(ACTION_RESTART_CODEX_DESKTOP.to_string()),
        }),
        _ => {}
    }

    warnings
}

fn build_warnings(
    build_info: BuildInfo,
    expected_local_binary_configured: bool,
) -> Vec<ServerRuntimeWarning> {
    if !expected_local_binary_configured || build_info.dirty != "true" {
        return Vec::new();
    }

    vec![ServerRuntimeWarning {
        code: "localBuildDirty".to_string(),
        message: "Running Codex was built from a dirty checkout; source edits are visible only after rebuilding, publishing the local Codex binary, and restarting the desktop app.".to_string(),
        action: Some(ACTION_PUBLISH_LOCAL_CODEX.to_string()),
    }]
}
