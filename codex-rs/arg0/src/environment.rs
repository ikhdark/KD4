use std::ffi::OsStr;
use std::ffi::OsString;
use std::path::Path;
use std::path::PathBuf;

use codex_install_context::InstallContext;
use codex_utils_home_dir::find_codex_home;

const ILLEGAL_ENV_VAR_PREFIX: &str = "CODEX_";

/// The caller must exclude concurrent environment access on Unix.
pub(super) unsafe fn prepare_package_path() {
    if let Some(updated_path) = path_env_with_package_path_dir(
        InstallContext::current(),
        std::env::var_os("PATH").as_deref(),
    ) {
        // SAFETY: The caller guarantees exclusive access during PATH setup.
        unsafe {
            std::env::set_var("PATH", updated_path);
        }
    }
}

/// Load env vars from ~/.codex/.env.
///
/// Security: Do not allow `.env` files to create or modify any variables
/// with names starting with `CODEX_`.
///
/// On Unix, the caller must exclude concurrent environment access.
pub(super) unsafe fn load_dotenv() {
    if let Ok(codex_home) = find_codex_home()
        && let dotenv_path = codex_home.join(".env")
        && dotenv_path.is_file()
        && let Ok(iter) = dotenvy::from_path_iter(dotenv_path)
    {
        // SAFETY: The caller guarantees exclusive access during dotenv loading.
        unsafe { set_filtered(iter) };
    }
}

/// Applies valid non-`CODEX_` entries, skipping malformed assignments.
/// The caller must exclude concurrent environment access on Unix.
unsafe fn set_filtered<I>(iter: I)
where
    I: IntoIterator<Item = Result<(String, String), dotenvy::Error>>,
{
    for result in iter {
        let (key, value) = match result {
            Ok(entry) => entry,
            // read_line consumes invalid UTF-8 lines. Other read errors may repeat
            // without advancing the reader, so stop instead of spinning.
            Err(dotenvy::Error::Io(err)) if err.kind() != std::io::ErrorKind::InvalidData => break,
            Err(_) => continue,
        };
        if key.to_ascii_uppercase().starts_with(ILLEGAL_ENV_VAR_PREFIX) {
            continue;
        }
        if key.is_empty() || key.contains(['=', '\0']) {
            eprintln!("WARNING: ignoring dotenv assignment with an invalid environment name");
            continue;
        }
        if value.contains('\0') {
            eprintln!("WARNING: ignoring dotenv assignment for {key:?}: value contains NUL");
            continue;
        }
        // SAFETY: The caller guarantees exclusive access during dotenv loading.
        unsafe { std::env::set_var(&key, &value) };
    }
}

fn path_env_with_package_path_dir(
    install_context: &InstallContext,
    existing_path: Option<&OsStr>,
) -> Option<OsString> {
    let path_dir = install_context
        .package_layout
        .as_ref()
        .and_then(|package_layout| package_layout.path_dir.as_ref())?;
    // Keep package precedence while stripping exact inherited duplicates.
    // Do not normalize or probe paths: spelling can matter on some filesystems.
    let entries = existing_path
        .into_iter()
        .flat_map(std::env::split_paths)
        .filter(|entry| entry.as_os_str() != path_dir.as_os_str());
    match join_path_with_entry(path_dir, entries) {
        Ok(path) => Some(path),
        Err(err) => {
            eprintln!("WARNING: could not prepend package PATH directory: {err}");
            None
        }
    }
}

fn join_path_with_entry(
    path_entry: &Path,
    entries: impl Iterator<Item = PathBuf>,
) -> std::io::Result<OsString> {
    std::env::join_paths(std::iter::once(path_entry.to_path_buf()).chain(entries))
        .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidInput, err))
}
