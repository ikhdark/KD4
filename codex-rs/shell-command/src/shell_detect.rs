use std::io;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

use codex_utils_pty::captured_command::BlockingRun;
use codex_utils_pty::captured_command::CaptureFailure;
use codex_utils_pty::captured_command::CapturePolicy;
use codex_utils_pty::captured_command::HelperAdmission;
use codex_utils_pty::captured_command::HelperConsole;
use codex_utils_pty::captured_command::HelperDescendants;
use codex_utils_pty::captured_command::run_blocking;

pub const PWSH_NAME: &str = "pwsh";

const VERSION_PROBE_TIMEOUT: Duration = Duration::from_secs(10);
const VERSION_PROBE_POLICY: CapturePolicy = CapturePolicy {
    stdout_limit: 64 * 1024,
    stderr_limit: None,
    admission: HelperAdmission::Uncounted,
    console: HelperConsole::Hidden,
    descendants: HelperDescendants::OutliveExit(|_| true),
};

/// Classify the executable name, not a shell selection or a trust decision.
pub fn is_pwsh_executable(path: impl AsRef<Path>) -> bool {
    path.as_ref()
        .as_os_str()
        .to_str()
        .and_then(|path| path.rsplit(['/', '\\']).next())
        .is_some_and(|name| {
            name.eq_ignore_ascii_case(PWSH_NAME) || name.eq_ignore_ascii_case("pwsh.exe")
        })
}

/// Locate the same trusted installation used by the executable and syntax parser.
pub fn installed_pwsh_path() -> io::Result<PathBuf> {
    let root = std::env::var_os("ProgramFiles")
        .map(PathBuf::from)
        .filter(|root| is_local_drive_path(root))
        .ok_or_else(|| io::Error::other("PowerShell 7 requires a local ProgramFiles directory"))?
        .canonicalize()?;
    let candidate = root.join("PowerShell").join("7").join("pwsh.exe");
    let executable = candidate.canonicalize().map_err(|error| {
        io::Error::new(
            error.kind(),
            format!("PowerShell 7 required at {}: {error}", candidate.display()),
        )
    })?;
    if !is_local_drive_path(&root)
        || !executable.starts_with(&root)
        || !is_pwsh_executable(&executable)
        || !executable.is_file()
    {
        return Err(io::Error::other(format!(
            "PowerShell 7 must be a local pwsh.exe under ProgramFiles: {}",
            candidate.display()
        )));
    }
    Ok(executable)
}

fn is_local_drive_path(path: &Path) -> bool {
    let Some(path) = path.to_str() else {
        return false;
    };
    let path = path.strip_prefix(r"\\?\").unwrap_or(path);
    matches!(path.as_bytes(), [drive, b':', b'\\' | b'/', ..] if drive.is_ascii_alphabetic())
}

/// Check the installed executable before returning its absolute path. No other
/// interpreter is tried if this installation cannot be started or is not v7.
pub fn resolve_pwsh() -> io::Result<PathBuf> {
    let executable = installed_pwsh_path()?;
    let mut command = Command::new(&executable);
    command.arg("--version");
    let run = BlockingRun { timeout: Some(VERSION_PROBE_TIMEOUT), ..Default::default() };
    let output = run_blocking(&mut command, &VERSION_PROBE_POLICY, run).map_err(|failure| {
        let action = match failure {
            CaptureFailure::Spawn(_) => "start",
            _ => "verify",
        };
        let error = match failure {
            CaptureFailure::TimedOut { .. } => {
                io::Error::new(io::ErrorKind::TimedOut, "version probe timed out")
            }
            failure => io::Error::from(failure),
        };
        io::Error::new(
            error.kind(),
            format!("could not {action} PowerShell 7 at {}: {error}", executable.display()),
        )
    })?;
    if !output.status.success()
        || !String::from_utf8_lossy(&output.stdout).trim().starts_with("PowerShell 7.")
    {
        return Err(io::Error::other(format!(
            "expected PowerShell major version 7 at {} (version probe status {}, output {:?})",
            executable.display(),
            output.status,
            String::from_utf8_lossy(&output.stdout).trim()
        )));
    }
    Ok(executable)
}
