use std::fs::File;
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;

use codex_app_server_protocol_types::DESKTOP_CLIENT_NAME;
use codex_app_server_protocol_types::DESKTOP_RUNTIME_RECEIPT_RELATIVE_PATH;
use codex_app_server_protocol_types::DesktopRuntimeReceipt;
use codex_utils_absolute_path::paths_match_after_normalization;
use serde::Deserialize;

use super::CheckStatus;
use super::DoctorCheck;
use crate::doctor::local_publish::PUBLISH_REMEDY;
use crate::doctor::local_publish::PUBLISH_TARGET_MISSING;
use crate::doctor::probe_command::command_output_with_timeout;
use crate::doctor::local_publish::target_is_file;

fn receipt_unavailable(err: &impl std::fmt::Display) -> String {
    format!("desktop runtime receipt status: {err}")
}

/// Checks backend provenance without starting or stopping Desktop. A matching
/// backend receipt alone cannot verify the GUI's actual connection.
pub(super) async fn desktop_runtime_chain_check(
    target_path: PathBuf,
    target_sha256: Result<String, String>,
    expected_codex_home: Option<PathBuf>,
    show_details: bool,
) -> DoctorCheck {
    let target_exists = target_is_file(&target_path).await;
    let mut details = vec![
        format!("local publish target: {}", target_path.display()),
        format!("local publish target exists: {target_exists}"),
    ];

    if !target_exists {
        return DoctorCheck::new(
            "desktop.runtime_chain",
            "desktop",
            CheckStatus::Warning,
            PUBLISH_TARGET_MISSING,
        )
        .details(details)
        .remediation(PUBLISH_REMEDY);
    }

    let (processes, matching_count) = match desktop_process_probe(&target_path).await {
        Ok(processes) => processes,
        Err(err) => {
            details.push(format!("desktop app-server probe: <unavailable: {err}>"));
            return DoctorCheck::new(
                "desktop.runtime_chain",
                "desktop",
                CheckStatus::Warning,
                "desktop app-server process could not be verified",
            )
            .details(details)
            .remediation("Restart Codex Desktop and rerun codex doctor.");
        }
    };
    push_desktop_process_details(&mut details, &processes, matching_count, show_details);

    if matching_count == 0 {
        return DoctorCheck::new(
            "desktop.runtime_chain",
            "desktop",
            CheckStatus::Warning,
            "No matching local app-server process was observed",
        )
        .details(details)
        .remediation("Restart Codex Desktop after publishing the local Codex binary.");
    }

    let Some(expected_codex_home) = expected_codex_home else {
        details.push("desktop runtime receipt: <CODEX_HOME unavailable>".to_string());
        return DoctorCheck::new(
            "desktop.runtime_chain",
            "desktop",
            CheckStatus::Warning,
            "Desktop CODEX_HOME could not be verified",
        )
        .details(details)
        .remediation("Set CODEX_HOME to the fork data home and restart Codex Desktop.");
    };
    let receipt_path = expected_codex_home.join(DESKTOP_RUNTIME_RECEIPT_RELATIVE_PATH);
    details.push(format!(
        "desktop runtime receipt: {}",
        receipt_path.display()
    ));
    let receipt = tokio::task::spawn_blocking(move || read_desktop_runtime_receipt(&receipt_path))
        .await
        .map_err(|err| err.to_string())
        .and_then(|result| result);
    let receipt = match receipt {
        Ok(receipt) => receipt,
        Err(err) => {
            details.push(receipt_unavailable(&err));
            return DoctorCheck::new(
                "desktop.runtime_chain",
                "desktop",
                CheckStatus::Warning,
                "Desktop runtime receipt is unavailable",
            )
            .details(details)
            .remediation("Restart Codex Desktop and wait for app-server initialization.");
        }
    };
    push_desktop_runtime_receipt_details(&mut details, &receipt);
    let desktop_path = processes
        .iter()
        .find(|process| process.pid == receipt.pid)
        .and_then(|process| process.desktop_path.clone());
    let validation = tokio::task::spawn_blocking(move || {
        validate_desktop_runtime_receipt(
            &receipt,
            &processes,
            &target_path,
            target_sha256.as_deref().map_err(String::as_str),
            std::process::id(),
            &expected_codex_home,
        )?;
        Ok(verify_desktop_gui_binding(
            &receipt,
            &target_path,
            desktop_path.as_deref(),
        ))
    })
    .await
    .map_err(|err| err.to_string())
    .and_then(|result| result);
    let gui_validation = match validation {
        Ok(result) => result,
        Err(err) => {
            details.push(receipt_unavailable(&err));
            return DoctorCheck::new(
                "desktop.runtime_chain",
                "desktop",
                CheckStatus::Warning,
                "Desktop runtime provenance does not match the selected local fork",
            )
            .details(details)
            .remediation("Restart Codex Desktop with the selected local binary and CODEX_HOME.");
        }
    };
    details.push(
        "app-server runtime receipt status: binary, build and CODEX_HOME matched".to_string(),
    );
    match gui_validation {
        Ok(proof) => {
            details.extend(proof);
            return DoctorCheck::new(
                "desktop.runtime_chain",
                "desktop",
                CheckStatus::Ok,
                "Desktop GUI connection is verified",
            )
            .details(details);
        }
        Err(err) => details.push(format!("Desktop GUI binding: unavailable; {err}")),
    }

    DoctorCheck::new(
        "desktop.runtime_chain",
        "desktop",
        CheckStatus::Warning,
        "Desktop GUI connection is unverified",
    )
    .details(details)
    .remediation("Obtain a GUI-bound transport/peer receipt before claiming Desktop activation; a client name or another matching app-server is insufficient.")
}

fn verify_desktop_gui_binding(
    receipt: &DesktopRuntimeReceipt,
    target_path: &Path,
    desktop_path: Option<&Path>,
) -> Result<Vec<String>, String> {
    if receipt.schema_version != 3
        || receipt.process_rpc_transport.as_deref() != Some("stdio")
        || receipt.connection_id != Some(0)
    {
        return Err("receipt has no connection-scoped Windows stdio identity".to_string());
    }
    let peer = receipt
        .stdio_peer
        .as_ref()
        .ok_or_else(|| "receipt has no OS-reported stdio peer".to_string())?;
    let desktop_path =
        desktop_path.ok_or_else(|| "installed Desktop executable is unavailable".to_string())?;
    #[cfg(windows)]
    {
        use codex_utils_build_info::windows_process::{StdioPeer, verify_stdio_peer};
        verify_stdio_peer(
            receipt.pid,
            StdioPeer {
                backend_creation_time: peer.backend_creation_time,
                input_handle: peer.input_handle,
                output_handle: peer.output_handle,
                peer_pid: peer.peer_pid,
                peer_creation_time: peer.peer_creation_time,
            },
            target_path,
            desktop_path,
        )
        .map_err(|err| err.to_string())?;
        Ok(vec![
            "Desktop GUI proof version: 1".to_string(),
            "Desktop GUI binding: verified live stdio peer".to_string(),
            format!("Desktop GUI executable: {}", desktop_path.display()),
            format!("Desktop GUI PID: {}", peer.peer_pid),
            format!("Desktop GUI creation time: {}", peer.peer_creation_time),
            format!(
                "Desktop backend creation time: {}",
                peer.backend_creation_time
            ),
        ])
    }
    #[cfg(not(windows))]
    {
        let _ = (peer, target_path, desktop_path);
        Err("Windows stdio peer verification is unavailable on this platform".to_string())
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "camelCase")]
struct DesktopProcessEvidence {
    pid: u32,
    path: Option<PathBuf>,
    is_app_server: bool,
    #[serde(default)]
    desktop_path: Option<PathBuf>,
}

fn read_desktop_runtime_receipt(path: &Path) -> Result<DesktopRuntimeReceipt, String> {
    let file = File::open(path).map_err(|err| err.to_string())?;
    serde_json::from_reader(file).map_err(|err| err.to_string())
}

fn validate_desktop_runtime_receipt(
    receipt: &DesktopRuntimeReceipt,
    processes: &[DesktopProcessEvidence],
    target_path: &Path,
    target_sha256: Result<&str, &str>,
    current_pid: u32,
    expected_codex_home: &Path,
) -> Result<(), String> {
    if !matches!(receipt.schema_version, 2 | 3) {
        return Err(format!(
            "unsupported schema version {}",
            receipt.schema_version
        ));
    }
    if receipt.client_name != DESKTOP_CLIENT_NAME {
        return Err(format!(
            "receipt client {} is not Codex Desktop",
            receipt.client_name
        ));
    }
    if receipt.pid == current_pid {
        return Err("receipt identifies the doctor process".to_string());
    }
    let Some(process) = processes.iter().find(|process| process.pid == receipt.pid) else {
        return Err(format!("receipt PID {} is not live", receipt.pid));
    };
    if !process.is_app_server {
        return Err(format!("receipt PID {} is not an app-server", receipt.pid));
    }
    if !process
        .path
        .as_deref()
        .is_some_and(|path| paths_match_after_normalization(path, target_path))
    {
        return Err("live receipt process is not running the selected binary".to_string());
    }
    if !paths_match_after_normalization(&receipt.executable_path, target_path) {
        return Err("receipt executable does not match the selected binary".to_string());
    }
    if !paths_match_after_normalization(&receipt.codex_home, expected_codex_home) {
        return Err("receipt CODEX_HOME does not match the intended fork home".to_string());
    }
    let target_sha256 =
        target_sha256.map_err(|err| format!("could not hash selected binary: {err}"))?;
    if receipt.executable_sha256 != target_sha256 {
        return Err("receipt executable hash does not match the selected binary".to_string());
    }
    Ok(())
}

fn push_desktop_runtime_receipt_details(
    details: &mut Vec<String>,
    receipt: &DesktopRuntimeReceipt,
) {
    details.push(format!("receipt PID: {}", receipt.pid));
    details.push(format!(
        "receipt executable: {}",
        receipt.executable_path.display()
    ));
    details.push(format!(
        "receipt CODEX_HOME: {}",
        receipt.codex_home.display()
    ));
    details.push(format!("receipt client: {}", receipt.client_name));
    details.push(format!(
        "receipt process RPC transport (not connection peer proof): {}",
        receipt.process_rpc_transport.as_deref().unwrap_or("<unavailable>")
    ));
    details.push(format!("receipt connection ID: {:?}", receipt.connection_id));
    details.push(format!(
        "receipt enabled features: {}",
        receipt.enabled_features.join(", ")
    ));
    details.push(format!("receipt build commit: {}", receipt.build_commit));
    details.push(format!("receipt build built: {}", receipt.build_built));
}

const MAX_DESKTOP_PROCESS_EVIDENCE: usize = 20;

fn desktop_process_filter(target_path: &Path) -> String {
    let name = target_path
        .file_name()
        .unwrap_or_default()
        .to_string_lossy();
    let name = name.replace('\\', "\\\\").replace('\'', "\\'");
    format!("Name='codex.exe' OR Name='{name}'")
}

async fn desktop_process_probe(
    target_path: &Path,
) -> Result<(Vec<DesktopProcessEvidence>, usize), String> {
    let mut command = std::process::Command::new("powershell");
    command
        .args([
            "-NoProfile",
            "-Command",
            r#"
$desktopPath = $env:CODEX_DOCTOR_DESKTOP_PATH
if ([string]::IsNullOrWhiteSpace($desktopPath)) {
    $package = Get-AppxPackage -Name OpenAI.Codex -ErrorAction Stop | Sort-Object Version -Descending | Select-Object -First 1
    if ($null -ne $package) {
        [xml]$manifest = Get-Content -LiteralPath (Join-Path $package.InstallLocation 'AppxManifest.xml') -Raw -ErrorAction Stop
        $application = @($manifest.Package.Applications.Application) | Where-Object { $_.Id -eq 'App' } | Select-Object -First 1
        if (-not [string]::IsNullOrWhiteSpace([string]$application.Executable)) {
            $desktopPath = Join-Path $package.InstallLocation ([string]$application.Executable)
        }
    }
}
Get-CimInstance Win32_Process -Filter $env:CODEX_DOCTOR_PROCESS_FILTER -OperationTimeoutSec 2 -ErrorAction Stop |
    Where-Object { $_.ProcessId -ne [uint32]$env:CODEX_DOCTOR_CURRENT_PID } |
    ForEach-Object {
        [pscustomobject]@{
            pid = [uint32]$_.ProcessId
            path = $_.ExecutablePath
            isAppServer = [bool]($_.CommandLine -match '(?i)(^|\s)app-server(?:\s|$)')
            desktopPath = $desktopPath
        } | ConvertTo-Json -Compress
    }
"#,
        ])
        .env("CODEX_DOCTOR_CURRENT_PID", std::process::id().to_string())
        .env("CODEX_DOCTOR_PROCESS_FILTER", desktop_process_filter(target_path));
    let output = command_output_with_timeout(command, Duration::from_secs(5)).await?;
    if !output.status.success() {
        return Err(format!("PowerShell exited with {}", output.status));
    }

    let processes = String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(|line| serde_json::from_str(line).map_err(|err| err.to_string()))
        .collect::<Result<Vec<_>, _>>()?;
    let target_path = target_path.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let processes = prioritize_desktop_processes(processes, &target_path);
        let matching_count =
            matching_desktop_app_servers(&processes, &target_path, std::process::id()).len();
        (processes, matching_count)
    })
    .await
    .map_err(|err| err.to_string())
}

fn prioritize_desktop_processes(
    mut processes: Vec<DesktopProcessEvidence>,
    target_path: &Path,
) -> Vec<DesktopProcessEvidence> {
    processes.sort_by_cached_key(|process| {
        let matches_target = process
            .path
            .as_deref()
            .is_some_and(|path| paths_match_after_normalization(path, target_path));
        std::cmp::Reverse((
            process.is_app_server && matches_target,
            process.is_app_server,
            matches_target,
        ))
    });
    processes
}

fn matching_desktop_app_servers<'a>(
    processes: &'a [self::DesktopProcessEvidence],
    target_path: &Path,
    current_pid: u32,
) -> Vec<&'a self::DesktopProcessEvidence> {
    processes
        .iter()
        .filter(|process| {
            process.pid != current_pid
                && process.is_app_server
                && process
                    .path
                    .as_deref()
                    .is_some_and(|path| paths_match_after_normalization(path, target_path))
        })
        .collect()
}

fn push_desktop_process_details(
    details: &mut Vec<String>,
    processes: &[self::DesktopProcessEvidence],
    matching_count: usize,
    show_details: bool,
) {
    details.push(format!("candidate codex processes: {}", processes.len()));
    details.push(format!(
        "matching local app-server processes: {matching_count}"
    ));
    if show_details {
        details.extend(
            processes
                .iter()
                .take(MAX_DESKTOP_PROCESS_EVIDENCE)
                .enumerate()
                .map(|(index, process)| {
                    format!(
                        "codex process #{}: pid={} path={} app-server={}",
                        index + 1,
                        process.pid,
                        process
                            .path
                            .as_deref()
                            .map(|path| path.display().to_string())
                            .unwrap_or_else(|| "<unavailable>".to_string()),
                        process.is_app_server,
                    )
                }),
        );
    }
}
