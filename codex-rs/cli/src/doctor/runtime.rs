//! Captures how this Codex process was launched.
//!
//! Runtime diagnostics answer provenance questions that are hard to infer from
//! user reports: which binary is running, which install channel it resembles,
//! which platform it targets, and whether the search command comes from bundled
//! package files or from PATH.

use std::env;
use std::fs::File;
use std::io::Read;
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;

use codex_code_mode::ProcessOwnedCodeModeSessionProvider;
use codex_code_mode_protocol::CodeModeSessionProvider;
use codex_install_context::InstallContext;
use codex_install_context::InstallMethod;
use codex_utils_build_info::BuildInfo;

use sha2::Digest;
use sha2::Sha256;
use tokio::time::timeout;

use super::CheckStatus;
use super::DoctorCheck;
use super::DoctorIssue;
use super::installation::describe_install_context;
use super::installation::doctor_install_context;
use super::push_path_detail;

/// Builds the process provenance row for the current Codex executable.
///
/// This check is informational and should not fail on its own; inconsistent
/// install state is reported by the installation and update checks instead.
pub(super) fn runtime_check() -> DoctorCheck {
    let current_exe = env::current_exe().ok();
    let install_context = doctor_install_context(current_exe.as_deref());
    let os = env::consts::OS;
    let arch = env::consts::ARCH;
    let platform = format!("{os}-{arch}");
    let install_method = install_method_name(&install_context);
    let build_info = BuildInfo::current();
    let mut details = vec![
        format!("version: {}", build_info.version),
        format!("platform: {platform}"),
        format!(
            "install method: {}",
            describe_install_context(&install_context)
        ),
        format!("commit: {}", build_info.commit),
        format!("dirty: {}", build_info.dirty),
        format!("profile: {}", build_info.profile),
        format!("built: {}", build_info.built),
    ];
    push_path_detail(&mut details, "current executable", current_exe.as_deref());

    DoctorCheck::new(
        "runtime.provenance",
        "runtime",
        CheckStatus::Ok,
        format!("running {install_method} on {platform}"),
    )
    .details(details)
}

/// Resolves the explicitly configured local binary, or the fork's implicit Windows LOCAL-KD
/// target.
pub(super) fn local_publish_target_path() -> Option<PathBuf> {
    let local_cli_path = env::var_os("CODEX_CLI_PATH")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from);
    let local_publish_dir = env::var_os("CODEX_LOCAL_PUBLISH_DIR")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from);
    let default_home = env::var_os("USERPROFILE")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from);

    local_publish_target_path_from_inputs(local_cli_path, local_publish_dir, default_home)
}

fn local_publish_target_path_from_inputs(
    local_cli_path: Option<PathBuf>,
    local_publish_dir: Option<PathBuf>,
    default_home: Option<PathBuf>,
) -> Option<PathBuf> {
    if let Some(path) = local_cli_path {
        return Some(path);
    }

    let publish_dir = match local_publish_dir {
        Some(path) => path,
        None => default_home?.join("Desktop").join("LOCAL-KD").join("bin"),
    };
    Some(publish_dir.join("codex.exe"))
}

/// Hashes the local publish target once for every check that reports or verifies it; the
/// payload is large enough that each read costs a noticeable fraction of a second.
pub(super) async fn target_sha256(target_path: &Path) -> Result<String, String> {
    let target_path = target_path.to_path_buf();
    tokio::task::spawn_blocking(move || file_sha256(&target_path))
        .await
        .map_err(|err| err.to_string())
        .and_then(|result| result)
}

/// Reports the local payload managed by the configured local publish path.
/// This is intentionally passive: it does not build, publish, restart, or
/// repair the desktop routing.
pub(super) async fn local_publish_check(
    target_path: PathBuf,
    target_sha256: Result<String, String>,
) -> DoctorCheck {
    let target = target_path.clone();
    let (current_exe, current_is_target) = tokio::task::spawn_blocking(move || {
        let current_exe = env::current_exe().ok();
        let current_is_target = current_exe
            .as_deref()
            .is_some_and(|current| same_path(current, &target));
        (current_exe, current_is_target)
    })
    .await
    .unwrap_or_else(|error| panic!("doctor local publish path comparison task panicked: {error:?}"));
    let build_info = BuildInfo::current();
    let mut details = vec![
        format!(
            "publish dir: {}",
            target_path.parent().unwrap_or(Path::new(".")).display()
        ),
        format!("target path: {}", target_path.display()),
        format!("target exists: {}", target_is_file(&target_path).await),
        format!("current executable is target: {current_is_target}"),
        format!("current version: {}", build_info.version),
        format!("current commit: {}", build_info.commit),
        format!("current dirty: {}", build_info.dirty),
        format!("current profile: {}", build_info.profile),
        format!("current built: {}", build_info.built),
    ];
    push_path_detail(&mut details, "current executable", current_exe.as_deref());

    match target_sha256 {
        Ok(hash) => details.push(format!("target sha256: {hash}")),
        Err(err) => details.push(format!("target sha256: <unavailable: {err}>")),
    }

    let version_probe_error = if target_is_file(&target_path).await {
        match command_version_lines(&target_path).await {
            Ok(lines) => {
                for (index, line) in lines.into_iter().enumerate() {
                    let label = if index == 0 {
                        "target version".to_string()
                    } else {
                        format!("target version detail #{index}")
                    };
                    details.push(format!("{label}: {line}"));
                }
                None
            }
            Err(err) => {
                details.push(format!("target version: <unavailable: {err}>"));
                Some(err)
            }
        }
    } else {
        details.push("target version: <missing>".to_string());
        None
    };

    let publish_readiness = if !target_is_file(&target_path).await {
        "missing target"
    } else if current_is_target {
        "current executable matches target path"
    } else {
        "current executable differs from target path"
    };
    details.push(format!("publish readiness: {publish_readiness}"));

    if let Some(repo_root) = tokio::task::spawn_blocking(source_repo_root)
        .await
        .unwrap_or_else(|error| panic!("doctor source checkout lookup task panicked: {error:?}"))
    {
        details.push(format!("source repo root: {}", repo_root.display()));
        details.push(format!(
            "detected checkout HEAD: {}",
            git_output(&repo_root, &["rev-parse", "--short", "HEAD"]).await
        ));
    } else {
        details.push("source repo root: <not detected>".to_string());
        details.push("detected checkout HEAD: <not detected>".to_string());
    }

    if !target_is_file(&target_path).await {
        return DoctorCheck::new(
            "local_publish.readiness",
            "local-publish",
            CheckStatus::Warning,
            "local publish target is missing",
        )
        .details(details)
        .issue(
            DoctorIssue::new(CheckStatus::Warning, "LOCAL-KD codex.exe is missing")
                .measured(target_path.display().to_string())
                .expected("existing local Codex desktop payload")
                .remedy("Run just publish-local-codex-final, then restart Codex Desktop.")
                .field("target path"),
        )
        .remediation("Run just publish-local-codex-final, then restart Codex Desktop.");
    }

    if let Some(err) = version_probe_error {
        return DoctorCheck::new(
            "local_publish.readiness",
            "local-publish",
            CheckStatus::Warning,
            "local publish target version could not be verified",
        )
        .details(details)
        .issue(
            DoctorIssue::new(CheckStatus::Warning, "local target version probe failed")
                .measured(err)
                .expected("a bounded, successful codex --version response")
                .field("target version"),
        )
        .remediation("Inspect the target version probe error and verify that the selected executable can run.");
    }

    if !current_is_target {
        return DoctorCheck::new(
            "local_publish.readiness",
            "local-publish",
            CheckStatus::Warning,
            "doctor is not running from the local publish target",
        )
        .details(details)
        .issue(
            DoctorIssue::new(
                CheckStatus::Warning,
                "running Codex binary differs from LOCAL-KD target",
            )
            .measured(
                current_exe
                    .as_deref()
                    .map(|path| path.display().to_string())
                    .unwrap_or_else(|| "none".to_string()),
            )
            .expected(target_path.display().to_string())
            .remedy(
                "Run the published LOCAL-KD codex.exe or restart Codex Desktop after publishing.",
            )
            .field("current executable")
            .field("target path"),
        );
    }

    DoctorCheck::new(
        "local_publish.readiness",
        "local-publish",
        CheckStatus::Ok,
        "local publish target is present",
    )
    .details(details)
}

/// Use the same override and sibling discovery as the runtime. Finding the host
/// is necessary for tool calls, but does not prove a compatible IPC handshake.
pub(super) fn code_mode_check() -> DoctorCheck {
    match ProcessOwnedCodeModeSessionProvider::default().availability() {
        Ok(()) => DoctorCheck::new(
            "runtime.code_mode",
            "code-mode",
            CheckStatus::Ok,
            "Code Mode host located",
        ),
        Err(error) => DoctorCheck::new(
            "runtime.code_mode",
            "code-mode",
            CheckStatus::Fail,
            "Code Mode host not found; tool calls are unavailable",
        )
        .detail(format!("host discovery: {error}"))
        .remediation(
            "Restore codex-code-mode-host.exe beside codex.exe or correct CODEX_CODE_MODE_HOST_PATH.",
        ),
    }
}

/// Native file search requires the same trusted helper used at tool admission.
/// A legacy command on PATH is not a substitute; never run it for this check.
pub(super) async fn search_check() -> DoctorCheck {
    const REPAIR: &str = "Restore the bundled ripgrep from the same package or local publish as codex.exe.";
    let (rg_command, _lease) = match InstallContext::current().open_bundled_rg() {
        Ok(command) => command,
        Err(err) => {
            let mut details = vec![
                "search provider: bundled".to_string(),
                format!("search command readiness: {err}"),
            ];
            // Thread search can still use PATH on an unpinned build. Report
            // that candidate separately without executing an untrusted helper.
            if let Ok((command, _lease)) = InstallContext::current().rg_command_for_launch() {
                match which::which(&command) {
                    Ok(path) => details.push(format!(
                        "thread search command (not executed): {}",
                        path.display()
                    )),
                    Err(error) => details.push(format!("thread search command: {error}")),
                }
            }
            return DoctorCheck::new(
                "runtime.search",
                "search",
                CheckStatus::Warning,
                "native file search unavailable: no verified bundled ripgrep",
            )
            .details(details)
            .remediation(REPAIR);
        }
    };
    let mut details = vec![
        format!("search command: {}", rg_command.display()),
        "search provider: bundled".to_string(),
    ];

    let status = match command_version_lines(&rg_command).await {
        Ok(lines) => {
            details.push(format!("search command readiness: {}", lines[0]));
            CheckStatus::Ok
        }
        Err(err) => {
            details.push(format!("search command readiness: {err}"));
            CheckStatus::Warning
        }
    };

    let summary = match status {
        CheckStatus::Ok => "search is OK (bundled)".to_string(),
        CheckStatus::Warning => "search command could not be verified".to_string(),
        CheckStatus::Fail => unreachable!(),
    };
    let mut check = DoctorCheck::new("runtime.search", "search", status, summary).details(details);
    if status != CheckStatus::Ok {
        check = check.remediation(REPAIR);
    }
    check
}

fn install_method_name(context: &InstallContext) -> &'static str {
    match &context.method {
        InstallMethod::Standalone { .. } => "standalone",
        InstallMethod::Npm => "npm",
        InstallMethod::Bun => "bun",
        InstallMethod::Pnpm => "pnpm",
        InstallMethod::Other => "local build",
    }
}

pub(super) async fn target_is_file(path: &Path) -> bool {
    tokio::fs::metadata(path)
        .await
        .is_ok_and(|metadata| metadata.is_file())
}

pub(super) fn same_path(left: &Path, right: &Path) -> bool {
    let left = left.canonicalize().unwrap_or_else(|_| left.to_path_buf());
    let right = right.canonicalize().unwrap_or_else(|_| right.to_path_buf());
    #[cfg(windows)]
    {
        left.to_string_lossy()
            .eq_ignore_ascii_case(&right.to_string_lossy())
    }
    #[cfg(not(windows))]
    {
        left == right
    }
}

fn file_sha256(path: &Path) -> Result<String, String> {
    let mut file = File::open(path).map_err(|err| err.to_string())?;
    let mut hasher = Sha256::new();
    let mut buffer = [0_u8; 16 * 1024];
    loop {
        let read = file.read(&mut buffer).map_err(|err| err.to_string())?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hex::encode(hasher.finalize()))
}

pub(super) async fn command_output_with_timeout(
    mut command: tokio::process::Command,
    duration: Duration,
) -> Result<std::process::Output, String> {
    command.kill_on_drop(true);
    match timeout(duration, command.output()).await {
        Ok(Ok(output)) => Ok(output),
        Ok(Err(err)) => Err(err.to_string()),
        Err(_) => Err(format!(
            "{:?} {:?} timed out after {} ms",
            command.as_std().get_program(),
            command.as_std().get_args().collect::<Vec<_>>(),
            duration.as_millis()
        )),
    }
}

async fn command_version_lines(path: &Path) -> Result<Vec<String>, String> {
    let mut command = tokio::process::Command::new(path);
    command.arg("--version");
    let output = command_output_with_timeout(command, Duration::from_secs(5)).await?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let lines = stdout
        .lines()
        .chain(stderr.lines())
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .take(5)
        .map(ToString::to_string)
        .collect::<Vec<_>>();
    if !output.status.success() {
        let detail = lines.first().map(String::as_str).unwrap_or("no output");
        return Err(format!("exit {}: {detail}", output.status));
    }
    if lines.is_empty() {
        return Err("command produced no version output".to_string());
    }
    Ok(lines)
}

fn source_repo_root() -> Option<PathBuf> {
    let mut candidates = Vec::new();
    if let Ok(cwd) = env::current_dir() {
        candidates.push(cwd);
    }
    if let Ok(exe) = env::current_exe()
        && let Some(parent) = exe.parent()
    {
        candidates.push(parent.to_path_buf());
    }

    for candidate in candidates {
        for ancestor in candidate.ancestors() {
            if ancestor.join("codex-rs").join("Cargo.toml").is_file()
                && ancestor
                    .join("scripts")
                    .join("install")
                    .join("publish-local-codex.ps1")
                    .is_file()
            {
                return Some(ancestor.to_path_buf());
            }
        }
    }
    None
}

async fn git_output(repo_root: &Path, args: &[&str]) -> String {
    let mut command = tokio::process::Command::new("git");
    command
        .env("GIT_OPTIONAL_LOCKS", "0")
        .arg("-C")
        .arg(repo_root)
        .args(args);
    let output = command_output_with_timeout(command, Duration::from_secs(2)).await;
    match output {
        Ok(output) if output.status.success() => String::from_utf8_lossy(&output.stdout)
            .lines()
            .next()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .unwrap_or("unknown")
            .to_string(),
        Ok(output) => format!("<unavailable: exit {}>", output.status),
        Err(err) => format!("<unavailable: {err}>"),
    }
}
