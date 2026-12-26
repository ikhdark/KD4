//! Reporting how Codex was installed.

mod npm_root;

use std::env;
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;

use codex_install_context::CodexPackageLayout;
use codex_install_context::InstallContext;
use codex_install_context::InstallDiscoveryIssue;
use codex_install_context::InstallMethod;

use super::CheckStatus;
use super::DoctorCheck;
use super::DoctorIssue;
use super::push_path_detail;
pub(super) use npm_root::NpmCheckContext;
pub(super) use npm_root::NpmRootCheck;
pub(super) use npm_root::npm_global_root_check;
use crate::doctor::probe_command::run_command_with_timeout;
use crate::doctor::probe_command::successful_command_stdout;
use crate::doctor::runtime::CURRENT_EXECUTABLE_LABEL;

pub(super) const IGNORED_LAUNCH_ENV: &str =
    "ignored inherited package-manager launch env for cargo-built binary";
// Labels of this check's details; the human report finds them by these.
pub(super) const INSTALL_CONTEXT_LABEL: &str = "install context";
pub(super) const MANAGED_BY_NPM_LABEL: &str = "managed by npm";
pub(super) const MANAGED_BY_BUN_LABEL: &str = "managed by bun";
pub(super) const MANAGED_BY_PNPM_LABEL: &str = "managed by pnpm";
pub(super) const MANAGED_PACKAGE_ROOT_LABEL: &str = "managed package root";
pub(super) const PATH_CODEX_ENTRIES_LABEL: &str = "PATH codex entries";
pub(super) const PATH_CODEX_ENTRY_PREFIX: &str = "PATH codex #";
const INSTALL_DISCOVERY_INCOMPLETE: &str = "Installation discovery reported incomplete or conflicting evidence";

pub(super) fn installation_check(show_details: bool) -> DoctorCheck {
    let mut details = Vec::new();
    let current_exe = env::current_exe().ok();
    push_path_detail(&mut details, CURRENT_EXECUTABLE_LABEL, current_exe.as_deref());
    let inherited_managed_env = inherited_managed_env_for_cargo_binary(current_exe.as_deref());
    let install_context = doctor_install_context(current_exe.as_deref());
    details.push(format!(
        "{INSTALL_CONTEXT_LABEL}: {}",
        describe_install_context(&install_context)
    ));
    if inherited_managed_env {
        details.push(
            IGNORED_LAUNCH_ENV.to_string(),
        );
    }
    details.push(format!(
        "{MANAGED_BY_NPM_LABEL}: {}",
        doctor_managed_by_npm(current_exe.as_deref())
    ));
    details.push(format!(
        "{MANAGED_BY_BUN_LABEL}: {}",
        env::var_os("CODEX_MANAGED_BY_BUN").is_some()
    ));
    details.push(format!(
        "{MANAGED_BY_PNPM_LABEL}: {}",
        env::var_os("CODEX_MANAGED_BY_PNPM").is_some()
    ));
    push_env_path_detail(
        &mut details,
        MANAGED_PACKAGE_ROOT_LABEL,
        "CODEX_MANAGED_PACKAGE_ROOT",
    );

    let discovery_issues = InstallContext::current_discovery_issues().iter()
        .filter(|issue| !inherited_managed_env || !matches!(issue, InstallDiscoveryIssue::ConflictingPackageManagers))
        .collect::<Vec<_>>();
    let (mut status, mut summary) = if discovery_issues.is_empty() {
        (CheckStatus::Ok, "installation looks consistent".to_string())
    } else {
        (CheckStatus::Warning, INSTALL_DISCOVERY_INCOMPLETE.to_string())
    };
    let mut path_probe_issue = None;

    match codex_path_entries() {
        Ok(path_entries) => {
            if path_entries.len() > 1 {
                details.push(format!("{PATH_CODEX_ENTRIES_LABEL}: {}", path_entries.len()));
            }
            if show_details || path_entries.len() > 1 {
                details.extend(
                    path_entries
                        .iter()
                        .enumerate()
                        .map(|(index, path)| format!("{PATH_CODEX_ENTRY_PREFIX}{}: {path}", index + 1)),
                );
            }
        }
        Err(err) => {
            details.push(format!("PATH codex probe: failed ({err})"));
            // The Windows where utility is not expected on other platforms.
            if cfg!(windows) {
                status = CheckStatus::Warning;
                summary = "Codex entries on PATH could not be checked".to_string();
                path_probe_issue = Some(
                    DoctorIssue::new(CheckStatus::Warning, "where codex probe failed")
                        .measured(err)
                        .expected("where codex returns matches or a no-match result")
                        .remedy("Verify that where.exe is available and can search PATH.")
                        .field("PATH codex probe"),
                );
            }
        }
    }

    let mut check = DoctorCheck::new("installation", "install", status, summary).details(details);
    for issue in discovery_issues {
        check = check.issue(DoctorIssue::new(CheckStatus::Warning, issue.to_string()));
    }
    if let Some(issue) = path_probe_issue {
        check = check.issue(issue);
    }
    if doctor_managed_by_npm(current_exe.as_deref()) {
        npm_global_root_check().apply(&mut check, NpmCheckContext::Installation);
    }
    check
}

pub(super) fn doctor_install_context(current_exe: Option<&Path>) -> InstallContext {
    if inherited_managed_env_for_cargo_binary(current_exe) {
        InstallContext {
            method: InstallMethod::Other,
            package_layout: None,
        }
    } else {
        InstallContext::current().clone()
    }
}

pub(super) fn doctor_managed_by_npm(current_exe: Option<&Path>) -> bool {
    env::var_os("CODEX_MANAGED_BY_NPM").is_some()
        && !inherited_managed_env_for_cargo_binary(current_exe)
}

fn inherited_managed_env_for_cargo_binary(current_exe: Option<&Path>) -> bool {
    if env::var_os("CODEX_MANAGED_BY_NPM").is_none()
        && env::var_os("CODEX_MANAGED_BY_BUN").is_none()
        && env::var_os("CODEX_MANAGED_BY_PNPM").is_none()
    {
        return false;
    }

    let Some(current_exe) = current_exe else {
        return false;
    };
    let components = current_exe
        .components()
        .map(|component| component.as_os_str().to_string_lossy())
        .collect::<Vec<_>>();
    components
        .windows(2)
        .any(|window| window[0] == "target" && matches!(window[1].as_ref(), "debug" | "release"))
}

pub(super) fn describe_install_context(context: &InstallContext) -> String {
    match &context.method {
        InstallMethod::Standalone {
            release_dir,
            resources_dir,
        } => match &context.package_layout {
            Some(package_layout) => {
                let resources = display_optional_path(package_layout.resources_dir.as_deref());
                let path = display_optional_path(package_layout.path_dir.as_deref());
                format!(
                    "standalone (windows, package {}, bin {}, resources {resources}, path {path})",
                    package_layout.package_dir.display(),
                    package_layout.bin_dir.display()
                )
            }
            None => {
                let resources = display_optional_path(resources_dir.as_deref());
                format!(
                    "standalone (windows, release {}, resources {resources})",
                    release_dir.display()
                )
            }
        },
        InstallMethod::Npm => {
            describe_method_with_package_layout("npm", context.package_layout.as_ref())
        }
        InstallMethod::Bun => {
            describe_method_with_package_layout("bun", context.package_layout.as_ref())
        }
        InstallMethod::Pnpm => {
            describe_method_with_package_layout("pnpm", context.package_layout.as_ref())
        }
        InstallMethod::Other => {
            describe_method_with_package_layout("other", context.package_layout.as_ref())
        }
    }
}

fn describe_method_with_package_layout(
    method: &str,
    package_layout: Option<&CodexPackageLayout>,
) -> String {
    match package_layout {
        Some(package_layout) => {
            let resources = display_optional_path(package_layout.resources_dir.as_deref());
            let path = display_optional_path(package_layout.path_dir.as_deref());
            format!(
                "{method} (package {}, bin {}, resources {resources}, path {path})",
                package_layout.package_dir.display(),
                package_layout.bin_dir.display()
            )
        }
        None => method.to_string(),
    }
}

fn display_optional_path(path: Option<&Path>) -> String {
    path.map(|path| path.display().to_string())
        .unwrap_or_else(|| "none".to_string())
}

fn codex_path_entries() -> Result<Vec<String>, String> {
    let output = run_command_with_timeout("where", ["codex"], Duration::from_secs(5))?;
    // Windows where.exe reports no matches with exit code 1.
    if cfg!(windows) && output.status.code() == Some(1) {
        return Ok(Vec::new());
    }
    Ok(successful_command_stdout(output)?
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect())
}

fn push_env_path_detail(details: &mut Vec<String>, label: &str, name: &str) {
    match env::var_os(name) {
        Some(path) => details.push(format!("{label}: {}", PathBuf::from(path).display())),
        None => details.push(format!("{label}: not set")),
    }
}
