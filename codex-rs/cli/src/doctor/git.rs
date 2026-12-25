use std::collections::BTreeSet;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::process::Output;
use std::time::Duration;

use codex_git_utils::get_git_repo_root;
use codex_utils_pty::captured_command::CaptureFailure;
use codex_utils_pty::captured_command::run_supervised;

use super::CheckStatus;
use super::DoctorCheck;
use super::DoctorIssue;
use super::probe_command::NO_VERSION_OUTPUT;
use super::probe_command::UNLIMITED_POLICY;

const GIT_EXECUTABLE_MISSING: &str = "Git repository detected but git executable was not found";
// Labels of this check's details; the human report finds them by these.
pub(super) const SELECTED_GIT_LABEL: &str = "selected git";
pub(super) const PATH_GIT_ENTRIES_LABEL: &str = "PATH git entries";
pub(super) const GIT_VERSION_LABEL: &str = "git version";
pub(super) const GIT_EXEC_PATH_LABEL: &str = "git exec path";
pub(super) const GIT_BUILD_OPTIONS_LABEL: &str = "git build options";
pub(super) const REPO_DETECTED_LABEL: &str = "repo detected";
pub(super) const REPO_ROOT_LABEL: &str = "repo root";
pub(super) const GIT_ENTRY_LABEL: &str = ".git entry";
pub(super) const GIT_BRANCH_LABEL: &str = "git branch";
pub(super) const CORE_FSMONITOR_LABEL: &str = "core.fsmonitor";
pub(super) const PATH_GIT_ENTRY_PREFIX: &str = "PATH git #";

const GIT_COMMAND_TIMEOUT: Duration = Duration::from_secs(/*secs*/ 2);

#[derive(Clone, Debug, Default, Eq, PartialEq)]
struct GitCheckInputs {
    selected_git: Option<PathBuf>,
    git_candidates: Vec<PathBuf>,
    git_version: Option<String>,
    git_version_error: Option<String>,
    git_exec_path: Option<String>,
    git_build_options: Option<String>,
    repo_root: Option<PathBuf>,
    git_entry: Option<String>,
    branch: Option<String>,
    core_fsmonitor: Option<String>,
}

pub(super) async fn git_check(cwd: &Path) -> DoctorCheck {
    let probe_cwd = cwd.to_path_buf();
    let (selected_git, git_candidates, repo_root) =
        match tokio::task::spawn_blocking(move || {
            let selected_git = which::which("git").ok();
            let git_candidates = git_candidates();
            let repo_root = get_git_repo_root(&probe_cwd);
            (selected_git, git_candidates, repo_root)
        })
        .await
        {
            Ok(inputs) => inputs,
            Err(err) => {
                return DoctorCheck::new(
                    "git.environment",
                    "git",
                    CheckStatus::Warning,
                    "Git environment could not be inspected",
                )
                .detail(format!("Git filesystem probe: {err}"));
            }
        };

    let (git_version, git_version_error, git_exec_path, git_build_options, branch, core_fsmonitor) =
        if let Some(git_path) = selected_git.as_deref() {
            let (version, exec_path, build_options, branch, fsmonitor) = tokio::join!(
                git_output(git_path, cwd, &["--version"]),
                git_output(git_path, cwd, &["--exec-path"]),
                git_output(git_path, cwd, &["version", "--build-options"]),
                git_output(git_path, cwd, &["rev-parse", "--abbrev-ref", "HEAD"]),
                git_output(git_path, cwd, &["config", "--get", "core.fsmonitor"]),
            );
            (
                version.as_ref().ok().cloned(),
                version.err(),
                exec_path.ok(),
                build_options.ok(),
                branch.ok(),
                fsmonitor.ok(),
            )
        } else {
            (None, None, None, None, None, None)
        };

    let git_entry = match repo_root.as_deref() {
        Some(root) => Some(git_entry_summary(root).await),
        None => None,
    };
    git_check_from_inputs(GitCheckInputs {
        selected_git,
        git_candidates,
        git_version,
        git_version_error,
        git_exec_path,
        git_build_options,
        git_entry,
        repo_root,
        branch,
        core_fsmonitor,
    })
}

fn git_check_from_inputs(inputs: GitCheckInputs) -> DoctorCheck {
    let mut details = Vec::new();
    match inputs.selected_git.as_deref() {
        Some(path) => details.push(format!("{SELECTED_GIT_LABEL}: {}", path.display())),
        None => details.push(format!("{SELECTED_GIT_LABEL}: not found")),
    }
    details.push(format!("{PATH_GIT_ENTRIES_LABEL}: {}", inputs.git_candidates.len()));
    for (index, path) in inputs.git_candidates.iter().enumerate() {
        details.push(format!("{PATH_GIT_ENTRY_PREFIX}{}: {}", index + 1, path.display()));
    }
    push_optional_detail(&mut details, GIT_VERSION_LABEL, inputs.git_version.as_deref());
    push_optional_detail(
        &mut details,
        "git version error",
        inputs.git_version_error.as_deref(),
    );
    push_optional_detail(
        &mut details,
        GIT_EXEC_PATH_LABEL,
        inputs.git_exec_path.as_deref(),
    );
    push_optional_detail(
        &mut details,
        GIT_BUILD_OPTIONS_LABEL,
        inputs.git_build_options.as_deref(),
    );
    match inputs.repo_root.as_deref() {
        Some(root) => {
            details.push(format!("{REPO_DETECTED_LABEL}: true"));
            details.push(format!("{REPO_ROOT_LABEL}: {}", root.display()));
        }
        None => details.push(format!("{REPO_DETECTED_LABEL}: false")),
    }
    push_optional_detail(&mut details, GIT_ENTRY_LABEL, inputs.git_entry.as_deref());
    push_optional_detail(
        &mut details,
        GIT_BRANCH_LABEL,
        normalized_branch(inputs.branch.as_deref()),
    );
    push_optional_detail(
        &mut details,
        CORE_FSMONITOR_LABEL,
        inputs
            .core_fsmonitor
            .as_deref()
            .filter(|value| !value.is_empty()),
    );

    let mut check = DoctorCheck::new(
        "git.environment",
        "git",
        CheckStatus::Ok,
        git_summary(&inputs),
    )
    .details(details);

    if inputs.selected_git.is_some() && inputs.git_version.is_none() {
        check.status = CheckStatus::Warning;
        check.summary = "Git executable found but could not be run".to_string();
        check = check.issue(
            DoctorIssue::new(
                CheckStatus::Warning,
                "Git executable was found on PATH but did not return a version",
            )
            .measured(inputs.git_version_error.clone().unwrap_or_else(|| "version unavailable".to_string()))
            .expected("git --version succeeds")
            .remedy("Inspect the Git version probe error and verify the selected executable and working directory.")
            .field(GIT_VERSION_LABEL)
            .field(SELECTED_GIT_LABEL),
        );
    } else if inputs.selected_git.is_none() && inputs.repo_root.is_some() {
        check.status = CheckStatus::Warning;
        check.summary = GIT_EXECUTABLE_MISSING.to_string();
        check = check.issue(
            DoctorIssue::new(
                CheckStatus::Warning,
                GIT_EXECUTABLE_MISSING,
            )
            .expected("git available on PATH")
            .remedy("Install Git or fix PATH so Codex can inspect repository metadata.")
            .field(SELECTED_GIT_LABEL),
        );
    } else if let Some(cause) =
        old_windows_git_warning(inputs.git_version.as_deref(), cfg!(windows))
    {
        check.status = CheckStatus::Warning;
        check.summary = cause.clone();
        check = check.issue(
            DoctorIssue::new(CheckStatus::Warning, cause)
                .measured(inputs.git_version.unwrap_or_else(|| "unknown".to_string()))
                .expected("current Git for Windows")
                .remedy(
                    "Update Git for Windows or the bundled Git executable Codex resolves first.",
                )
                .field(GIT_VERSION_LABEL)
                .field(SELECTED_GIT_LABEL),
        );
    }

    check
}

fn git_summary(inputs: &GitCheckInputs) -> String {
    match inputs.git_version.as_deref() {
        Some(version) => version.to_string(),
        None if inputs.selected_git.is_some() => {
            "git executable found; version unavailable".to_string()
        }
        None => "git executable not found".to_string(),
    }
}

fn push_optional_detail(details: &mut Vec<String>, label: &str, value: Option<&str>) {
    if let Some(value) = value {
        details.push(format!("{label}: {value}"));
    }
}

fn normalized_branch(branch: Option<&str>) -> Option<&str> {
    match branch {
        Some("HEAD") => Some("detached HEAD"),
        Some(value) if !value.is_empty() => Some(value),
        _ => None,
    }
}

fn git_candidates() -> Vec<PathBuf> {
    let Ok(candidates) = which::which_all("git") else {
        return Vec::new();
    };
    let mut seen = BTreeSet::new();
    candidates
        .filter(|candidate| seen.insert(candidate.clone()))
        .collect()
}

async fn git_output(git_path: &Path, cwd: &Path, args: &[&str]) -> Result<String, String> {
    let mut command = Command::new(git_path);
    command
        .env("GIT_OPTIONAL_LOCKS", "0")
        .args(args)
        .current_dir(cwd);
    let output = run_supervised(command, &UNLIMITED_POLICY, GIT_COMMAND_TIMEOUT, |_| true)
        .await
        .map_err(|failure| match failure {
            CaptureFailure::TimedOut { .. } => format!(
                "{} {args:?} timed out after {} ms (cwd: {})",
                git_path.display(),
                GIT_COMMAND_TIMEOUT.as_millis(),
                cwd.display()
            ),
            failure => failure.to_string(),
        })?;
    command_output_text(output)
}

fn command_output_text(output: Output) -> Result<String, String> {
    if !output.status.success() {
        return Err(format!(
            "exited with {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let normalized = stdout
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join("; ");
    if normalized.is_empty() {
        Err(NO_VERSION_OUTPUT.to_string())
    } else {
        Ok(normalized)
    }
}

async fn git_entry_summary(repo_root: &Path) -> String {
    let entry = repo_root.join(".git");
    match tokio::fs::metadata(&entry).await {
        Ok(metadata) if metadata.is_dir() => "directory".to_string(),
        Ok(metadata) if metadata.is_file() => match tokio::fs::read_to_string(&entry).await {
            Ok(contents) => match contents
                .strip_prefix("gitdir:")
                .map(str::trim)
                .filter(|path| !path.is_empty())
            {
                Some(path) => format!("file -> {path}"),
                None => "malformed pointer file".to_string(),
            },
            Err(err) => format!("unreadable pointer file ({err})"),
        },
        Ok(_) => "other".to_string(),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => "missing".to_string(),
        Err(err) => format!("unreadable ({err})"),
    }
}

fn old_windows_git_warning(version: Option<&str>, is_windows: bool) -> Option<String> {
    if !is_windows {
        return None;
    }
    let version = version?;
    if version.to_ascii_lowercase().contains("msysgit") {
        return Some("old msysgit installation may corrupt Windows TUI rendering".to_string());
    }
    let parsed = parse_git_version(version)?;
    if parsed.major < 2 || (parsed.major == 2 && parsed.minor <= 34) {
        return Some("old Git for Windows may corrupt Windows TUI rendering".to_string());
    }
    None
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct ParsedGitVersion {
    major: u32,
    minor: u32,
    patch: u32,
}

fn parse_git_version(version: &str) -> Option<ParsedGitVersion> {
    let version = version.strip_prefix("git version ")?;
    let numeric = version
        .split_whitespace()
        .next()?
        .split(".windows.")
        .next()
        .unwrap_or(version);
    let mut parts = numeric.split('.');
    Some(ParsedGitVersion {
        major: parts.next()?.parse().ok()?,
        minor: parts.next()?.parse().ok()?,
        patch: parts.next().unwrap_or("0").parse().ok()?,
    })
}

