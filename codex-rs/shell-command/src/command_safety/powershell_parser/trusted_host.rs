//! Owns which PowerShell executable is trusted.

use std::fs;
use std::path::Path;
use std::path::PathBuf;

use crate::shell_detect::installed_pwsh_path;
use crate::shell_detect::is_pwsh_executable;

pub(crate) fn is_trusted_powershell_host(executable: &str) -> bool {
    trusted_powershell_host_path(executable).is_some()
}

pub(crate) fn trusted_powershell_host_path(executable: &str) -> Option<PathBuf> {
    if !is_pwsh_executable(executable) || windows_path_is_remote_or_device(Path::new(executable)) {
        return None;
    }
    let trusted_executable = installed_pwsh_path().ok()?;
    requested_executable_matches_trusted(executable, &trusted_executable)
        .then_some(trusted_executable)
}

pub(super) fn requested_executable_matches_trusted(executable: &str, trusted: &Path) -> bool {
    let requested = Path::new(executable);
    if requested.is_absolute() || requested.components().count() > 1 {
        return windows_explicit_path_matches_trusted(requested, trusted);
    }

    {
        // Windows executable lookup checks the application directory and current directory before
        // PATH. Reject a same-named shadow executable there even when PATH resolves to the trusted
        // PowerShell installation.
        if let Some(application_dir) = std::env::current_exe()
            .ok()
            .and_then(|path| path.parent().map(Path::to_path_buf))
            && let Some(matches) =
                existing_path_matches_trusted(&application_dir.join(requested), trusted)
        {
            return matches;
        }
        if let Ok(current_dir) = std::env::current_dir()
            && let Some(matches) =
                existing_path_matches_trusted(&current_dir.join(requested), trusted)
        {
            return matches;
        }
    }

    which::which(executable)
        .ok()
        .filter(|path| !windows_path_is_remote_or_device(path))
        .and_then(|path| fs::canonicalize(path).ok())
        .is_some_and(|path| path == trusted)
}

fn windows_explicit_path_matches_trusted(requested: &Path, trusted: &Path) -> bool {
    if windows_path_is_remote_or_device(requested) {
        return false;
    }
    let requested = if requested.is_absolute() {
        requested.to_path_buf()
    } else {
        let Ok(current_dir) = std::env::current_dir() else {
            return false;
        };
        current_dir.join(requested)
    };
    existing_path_matches_trusted(&requested, trusted).unwrap_or(false)
}

pub(super) fn windows_path_is_remote_or_device(path: &Path) -> bool {
    let text = path.as_os_str().to_string_lossy();
    if !matches!(text.as_bytes(), [b'\\' | b'/', b'\\' | b'/', ..]) {
        return false;
    }
    // An extended-length drive path is local. Reject UNC (including verbatim
    // UNC), device namespaces, global roots and all non-drive verbatim paths.
    // Verbatim paths do not normalize forward slashes.
    !text.strip_prefix(r"\\?\").is_some_and(|path| {
        matches!(path.as_bytes(), [drive, b':', b'\\', ..] if drive.is_ascii_alphabetic())
            && !path.contains('/')
    })
}

fn existing_path_matches_trusted(path: &Path, trusted: &Path) -> Option<bool> {
    if windows_path_is_remote_or_device(path) {
        return Some(false);
    }
    let mut candidates = vec![path.to_path_buf()];

    if path.extension().is_none() {
        let mut with_exe = path.to_path_buf();
        with_exe.set_extension("exe");
        candidates.push(with_exe);
    }

    let canonical_candidates: Vec<PathBuf> = candidates
        .into_iter()
        .filter_map(|candidate| fs::canonicalize(candidate).ok())
        .filter(|candidate| candidate.is_file())
        .collect();
    (!canonical_candidates.is_empty()).then(|| {
        canonical_candidates
            .iter()
            .all(|candidate| candidate == trusted)
    })
}
