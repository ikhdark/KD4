//! Derive check descriptions and actionable notes for the human report.

use super::super::CheckHighlight;
use super::CheckStatus;
use super::DisplayStatus;
use super::DoctorCheck;
use super::DoctorNote;
use super::DoctorReport;
use super::HumanOutputOptions;
use super::detail;
use super::display_status;
use super::inline_separator;
use crate::doctor::companion_binaries;
use crate::doctor::config;
use crate::doctor::git;
use crate::doctor::mcp;
use crate::doctor::network;
use crate::doctor::runtime;
use crate::doctor::state;
use crate::doctor::system;
use crate::doctor::updates;

/// Follows the version in the update note; the renderer splits the note at it.
pub(super) const UPDATE_AVAILABLE: &str = " available";

pub(super) fn row_description(check: &DoctorCheck, options: HumanOutputOptions) -> String {
    if matches!(check.status, CheckStatus::Warning | CheckStatus::Fail) && !check.issues.is_empty()
    {
        return issue_summary(check);
    }
    if matches!(check.status, CheckStatus::Warning | CheckStatus::Fail)
        && let Some(remediation) = &check.remediation
    {
        let dash = if options.ascii { " - " } else { " — " };
        let summary = &check.summary;
        return format!("{summary}{dash}{remediation}");
    }

    display_summary(check, options)
}

fn issue_summary(check: &DoctorCheck) -> String {
    match check.issues.as_slice() {
        [] => check.summary.clone(),
        [issue] => issue.cause.clone(),
        issues => format!(
            "{} issues - {}",
            issues.len(),
            issues
                .iter()
                .take(2)
                .map(|issue| issue.cause.as_str())
                .collect::<Vec<_>>()
                .join("; ")
        ),
    }
}

pub(super) fn notes_for_report(report: &DoctorReport, options: HumanOutputOptions) -> Vec<DoctorNote> {
    let mut notes = Vec::new();
    if let Some(check) = find_check(report, "updates") {
        update_note(check, report)
            .into_iter()
            .for_each(|note| notes.push(note));
    }
    if let Some(check) = find_check(report, "state") {
        rollout_note(check, options)
            .into_iter()
            .for_each(|note| notes.push(note));
    }
    non_ok_notes(report)
        .into_iter()
        .for_each(|note| notes.push(note));
    notes
}

fn find_check<'a>(report: &'a DoctorReport, category: &str) -> Option<&'a DoctorCheck> {
    report
        .checks
        .iter()
        .find(|check| check.category == category)
}

fn update_note(check: &DoctorCheck, report: &DoctorReport) -> Option<DoctorNote> {
    if check.highlight != Some(CheckHighlight::UpdateAvailable) {
        return None;
    }
    let latest = detail::detail_value(check, updates::LATEST_VERSION_LABEL)
        .unwrap_or_else(|| "newer version".to_string());
    Some(DoctorNote {
        status: DisplayStatus::Update,
        name: "updates".to_string(),
        summary: format!("{latest}{UPDATE_AVAILABLE} (current {})", report.codex_version),
    })
}

fn rollout_note(check: &DoctorCheck, options: HumanOutputOptions) -> Option<DoctorNote> {
    let sep = inline_separator(options);
    let active = detail::detail_value(check, state::ACTIVE_ROLLOUTS_LABEL)?;
    let (files, bytes) = detail::rollout_files_and_bytes(&active)?;
    if files < 1000 && bytes < 1024 * 1024 * 1024 {
        return None;
    }
    Some(DoctorNote {
        status: DisplayStatus::Warning,
        name: "rollouts".to_string(),
        summary: format!(
            "{} active files{sep}{} on disk",
            detail::format_count(files),
            detail::format_bytes(bytes)
        ),
    })
}

fn non_ok_notes(report: &DoctorReport) -> Vec<DoctorNote> {
    report
        .checks
        .iter()
        .filter(|check| matches!(check.status, CheckStatus::Warning | CheckStatus::Fail))
        .map(|check| DoctorNote {
            status: display_status(check),
            name: check.category.clone(),
            summary: actionable_note_summary(check),
        })
        .collect()
}

fn actionable_note_summary(check: &DoctorCheck) -> String {
    if !check.issues.is_empty() {
        return issue_summary(check);
    }
    if let Some(remediation) = &check.remediation {
        return format!("{} - {remediation}", check.summary);
    }
    check.summary.clone()
}

fn display_summary(check: &DoctorCheck, options: HumanOutputOptions) -> String {
    match check.category.as_str() {
        "system" => system_summary(check),
        "runtime" => runtime_summary(check),
        "install" if check.status == CheckStatus::Ok => "consistent".to_string(),
        "search" => search_summary(check),
        "git" => git_summary(check),
        "state" => state_summary(check),
        "config" if check.status == CheckStatus::Ok => "loaded".to_string(),
        "mcp" => mcp_summary(check, options),
        "permissions" => permissions_summary(check, options),
        "network" => network_summary(check),
        "websocket" => websocket_summary(check, options),
        _ => check.summary.clone(),
    }
}

fn system_summary(check: &DoctorCheck) -> String {
    detail::detail_value(check, system::OS_LANGUAGE_LABEL).unwrap_or_else(|| check.summary.clone())
}

fn runtime_summary(check: &DoctorCheck) -> String {
    if detail::detail_value(check, runtime::PROFILE_LABEL).is_some_and(|profile| profile == "debug") {
        return "local debug build".to_string();
    }
    detail::detail_value(check, runtime::INSTALL_METHOD_LABEL).unwrap_or_else(|| check.summary.clone())
}

fn search_summary(check: &DoctorCheck) -> String {
    let provider = detail::detail_value(check, companion_binaries::SEARCH_PROVIDER_LABEL);
    let command = detail::detail_value(check, companion_binaries::SEARCH_COMMAND_LABEL);
    let readiness = detail::detail_value(check, companion_binaries::SEARCH_READINESS_LABEL);
    match (readiness, provider, command) {
        (Some(readiness), Some(provider), Some(command)) if check.status == CheckStatus::Ok => {
            format!("{readiness} ({provider}, `{command}`)")
        }
        _ => check.summary.clone(),
    }
}

fn git_summary(check: &DoctorCheck) -> String {
    detail::detail_value(check, git::GIT_VERSION_LABEL)
        .or_else(|| detail::detail_value(check, git::SELECTED_GIT_LABEL))
        .unwrap_or_else(|| check.summary.clone())
}

fn state_summary(check: &DoctorCheck) -> String {
    if check.highlight == Some(CheckHighlight::DatabasesHealthy) {
        "databases healthy".to_string()
    } else {
        check.summary.clone()
    }
}

fn mcp_summary(check: &DoctorCheck, options: HumanOutputOptions) -> String {
    let sep = inline_separator(options);
    let Some(count) = detail::detail_value(check, mcp::CONFIGURED_SERVERS_LABEL) else {
        return check.summary.clone();
    };
    let disabled =
        detail::detail_value(check, mcp::DISABLED_SERVERS_LABEL).unwrap_or_else(|| "0".to_string());
    let transports = check
        .details
        .iter()
        .filter_map(|detail| detail.split_once(" servers: "))
        .filter(|(transport, _)| *transport != "configured" && *transport != "disabled")
        .map(|(transport, count)| format!("{count} {transport}"))
        .collect::<Vec<_>>();
    if transports.is_empty() {
        format!("{count} servers{sep}{disabled} disabled")
    } else {
        format!(
            "{} server ({}){sep}{} disabled",
            count,
            transports.join(", "),
            disabled
        )
    }
}

fn permissions_summary(check: &DoctorCheck, options: HumanOutputOptions) -> String {
    let sep = inline_separator(options);
    match detail::detail_value(check, config::APPROVAL_POLICY_LABEL) {
        Some(approval) => format!("full access{sep}approval {approval}"),
        None => check.summary.clone(),
    }
}

fn network_summary(check: &DoctorCheck) -> String {
    detail::detail_value(check, "proxy env vars")
        .map(|value| {
            if value == "none" {
                "no proxy env vars".to_string()
            } else {
                "proxy env vars present".to_string()
            }
        })
        .unwrap_or_else(|| check.summary.clone())
}

fn websocket_summary(check: &DoctorCheck, options: HumanOutputOptions) -> String {
    let sep = inline_separator(options);
    let status = detail::detail_value(check, network::HANDSHAKE_RESULT_LABEL)
        .or_else(|| detail::detail_value(check, "handshake status"));
    let timeout = detail::detail_value(check, network::CONNECT_TIMEOUT_LABEL)
        .map(|value| value.replace("000 ms", "s").replace(" ms", "ms"));
    match (status, timeout) {
        (Some(status), Some(timeout)) => format!("connected ({status}){sep}{timeout} timeout"),
        _ => check.summary.clone(),
    }
}
