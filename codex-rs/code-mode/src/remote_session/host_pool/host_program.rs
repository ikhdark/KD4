//! Owns the location of the host executable.

use std::ffi::OsString;
use std::io;
use std::path::Path;
use std::path::PathBuf;

const CODE_MODE_HOST_PATH_ENV: &str = "CODEX_CODE_MODE_HOST_PATH";

pub(in crate::remote_session) fn default_host_program() -> PathBuf {
    resolve_host_program(
        std::env::var_os(CODE_MODE_HOST_PATH_ENV),
        std::env::current_exe(),
    )
}

fn resolve_host_program(
    override_path: Option<OsString>,
    current_exe: io::Result<PathBuf>,
) -> PathBuf {
    if let Some(path) = override_path {
        return PathBuf::from(path);
    }
    let executable_name = format!("codex-code-mode-host{}", std::env::consts::EXE_SUFFIX);
    if let Ok(current_exe) = current_exe
        && let Some(parent) = current_exe.parent()
    {
        return parent.join(&executable_name);
    }
    PathBuf::from(executable_name)
}

pub(super) fn locate_host_program(program: &Path) -> Result<PathBuf, String> {
    which::which(program).map_err(|error| {
        format!("failed to locate code-mode host {}: {error}", program.display())
    })
}
