//! Debug capture replaces HTTP delivery, even if opening or appending to the file fails.

use std::fs::File;
use std::fs::OpenOptions;
use std::io;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;

pub(crate) const ANALYTICS_EVENTS_CAPTURE_FILE_ENV_VAR: &str =
    "CODEX_ANALYTICS_EVENTS_CAPTURE_FILE";

pub(super) fn path_from_env() -> Option<PathBuf> {
    std::env::var_os(ANALYTICS_EVENTS_CAPTURE_FILE_ENV_VAR)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

pub(super) async fn run_io(
    path: PathBuf,
    operation: &'static str,
    run: impl FnOnce(&std::path::Path) -> std::io::Result<()> + Send + 'static,
) {
    let display_path = path.clone();
    // The ordered dispatch owner awaits one write at a time. Open per append
    // as before so replacing/rotating the capture path is still supported.
    match tokio::task::spawn_blocking(move || run(&path)).await {
        Ok(Ok(())) => {}
        Ok(Err(err)) => tracing::error!(
            target: super::CLIENT_TARGET,
            path = %display_path.display(), operation,
            "analytics event capture failed; network delivery remains disabled: {err}"
        ),
        Err(err) => tracing::error!(
            target: super::CLIENT_TARGET,
            path = %display_path.display(), operation,
            "analytics event capture worker failed; network delivery remains disabled: {err}"
        ),
    }
}

pub(crate) fn initialize(path: &Path) -> io::Result<()> {
    open_capture_file(path).map(drop)
}

pub(crate) fn append_payload(path: &Path, mut payload: Vec<u8>) -> io::Result<()> {
    payload.push(b'\n');
    let mut file = open_capture_file(path)?;
    file.write_all(&payload)?;
    file.flush()
}

fn open_capture_file(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.create(true).append(true);

    options.open(path)
}
