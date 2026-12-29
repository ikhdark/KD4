//! Diagnoses whether Codex update paths target the running installation.
//!
//! Update diagnostics combine install-channel hints and a bounded
//! latest-version probe. For npm-managed launches, this module also
//! verifies that npm install -g would update the package root that launched the
//! current process, which catches PATH and prefix mismatches before the user runs
//! an update command.

use codex_install_context::InstallContext;
use codex_install_context::is_newer_version;
use codex_install_context::is_source_build_version;
use codex_install_context::update_command;
use codex_install_context::version_from_release_tag;
use serde::Deserialize;

use super::CheckHighlight;
use super::CheckStatus;
use super::DoctorCheck;
use super::installation::NpmCheckContext;
use super::installation::NpmRootCheck;
use super::installation::doctor_install_context;
use super::installation::doctor_managed_by_npm;
use super::installation::npm_global_root_check;
use codex_http_client::ClientRouteClass;
use codex_login::default_client::create_client_pool_without_request_logging;
use std::time::Duration;

// Labels of this check's details; the human report finds them by these.
pub(super) const LATEST_VERSION_LABEL: &str = "latest version";

const GITHUB_LATEST_RELEASE_URL: &str = codex_install_context::LATEST_RELEASE_API_URL;

/// Builds the update-health row for the current installation.
///
/// Network failures while fetching latest-version metadata degrade the row to a
/// warning instead of failing doctor outright; update freshness is useful
/// support context but should not mask more direct install/config failures.
pub(super) async fn updates_check() -> DoctorCheck {
    let current_exe = std::env::current_exe().ok();
    let install_context = doctor_install_context(current_exe.as_deref());
    let npm_result = if doctor_managed_by_npm(current_exe.as_deref()) {
        Some(tokio::task::spawn_blocking(npm_global_root_check)
            .await
            .unwrap_or_else(|error| NpmRootCheck::NpmUnavailable(error.to_string())))
    } else {
        None
    };
    let current_version = codex_utils_build_info::CODEX_VERSION;
    let latest = if is_source_build_version(current_version) {
        None
    } else {
        Some(fetch_latest_github_release_version().await)
    };
    updates_check_from_inputs(
        &install_context,
        npm_result,
        current_version,
        latest,
    )
}

fn updates_check_from_inputs(
    install_context: &InstallContext,
    npm_result: Option<NpmRootCheck>,
    current_version: &str,
    latest: Option<Result<String, String>>,
) -> DoctorCheck {
    let update_action = update_command(install_context)
        .unwrap_or_else(|| "manual or unknown".to_string());
    let mut check = DoctorCheck::new(
        "updates.status",
        "updates",
        CheckStatus::Ok,
        "update configuration is locally consistent",
    )
    .detail(format!("update action: {update_action}"));
    if let Some(npm_result) = npm_result {
        npm_result.apply(&mut check, NpmCheckContext::Updates);
    }

    match latest {
        None => check.details.push("latest version probe: skipped for source build".to_string()),
        Some(Ok(latest_version)) => {
            let comparison = match is_newer_version(&latest_version, current_version) {
                Some(true) => {
                    check.highlight = Some(CheckHighlight::UpdateAvailable);
                    "newer version is available"
                }
                Some(false) => "current version is not older",
                None => {
                    if check.status == CheckStatus::Ok {
                        check.summary = "update versions could not be compared".to_string();
                    }
                    check.status = check.status.max(CheckStatus::Warning);
                    "version comparison unavailable"
                }
            };
            check.details.push(format!("{LATEST_VERSION_LABEL}: {latest_version}"));
            check.details.push(format!("latest version status: {comparison}"));
        }
        Some(Err(err)) => {
            if check.status == CheckStatus::Ok {
                check.summary = "update freshness could not be checked".to_string();
            }
            check.status = check.status.max(CheckStatus::Warning);
            check.details.push(format!("latest version probe: {err}"));
        }
    }
    check
}

async fn fetch_latest_github_release_version() -> Result<String, String> {
    #[derive(Deserialize)]
    struct ReleaseInfo {
        tag_name: String,
    }

    let info: ReleaseInfo = create_client_pool_without_request_logging(ClientRouteClass::Other)
        .get(GITHUB_LATEST_RELEASE_URL)
        .timeout(Duration::from_secs(5))
        .send()
        .await
        .map_err(|error| error.without_url().to_string())?
        .error_for_status()
        .map_err(|error| error.without_url().to_string())?
        .json()
        .await
        .map_err(|error| error.without_url().to_string())?;
    version_from_release_tag(&info.tag_name)
        .map(str::to_owned)
        .ok_or_else(|| format!("failed to parse latest tag {}", info.tag_name))
}
