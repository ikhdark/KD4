//! Staging and bounded diagnostics shared by Git and npm plugin sources.
use std::fs;
use std::path::Path;
use tempfile::TempDir;

pub(crate) fn plugin_source_tempdir(codex_home: &Path) -> Result<TempDir, String> {
    let staging_root = codex_home.join("plugins/.marketplace-plugin-source-staging");
    fs::create_dir_all(&staging_root).map_err(|err| {
        format!(
            "failed to create marketplace plugin source staging directory {}: {err}",
            staging_root.display()
        )
    })?;
    tempfile::Builder::new()
        .prefix("marketplace-plugin-source-")
        .tempdir_in(&staging_root)
        .map_err(|err| {
            format!(
                "failed to create marketplace plugin source staging directory in {}: {err}",
                staging_root.display()
            )
        })
}

pub(crate) fn plugin_source_exit_error(context: &str, output: &std::process::Output) -> String {
    tracing::trace!(
        target: "codex_core_plugins::source_diagnostics",
        command = context,
        status = %output.status,
        stdout = %String::from_utf8_lossy(&output.stdout),
        stderr = %String::from_utf8_lossy(&output.stderr),
        "full marketplace plugin subprocess diagnostics",
    );
    format!(
        "{context} failed with status {}\nstdout:\n{}\nstderr:\n{}",
        output.status,
        plugin_source_diagnostic_excerpt(&output.stdout),
        plugin_source_diagnostic_excerpt(&output.stderr),
    )
}

pub(crate) fn plugin_source_runner_error(context: &str, err: &str) -> String {
    tracing::trace!(
        target: "codex_core_plugins::source_diagnostics",
        command = context,
        error = err,
        "full marketplace plugin subprocess runner diagnostics",
    );
    plugin_source_diagnostic_excerpt(err.as_bytes())
}

fn plugin_source_diagnostic_excerpt(bytes: &[u8]) -> String {
    const EXCERPT_BYTES: usize = 1024;
    if bytes.len() <= EXCERPT_BYTES {
        return String::from_utf8_lossy(bytes).trim().to_string();
    }
    let half = EXCERPT_BYTES / 2;
    format!(
        "{}\n… {} bytes omitted …\n{}",
        String::from_utf8_lossy(&bytes[..half]).trim(),
        bytes.len() - EXCERPT_BYTES,
        String::from_utf8_lossy(&bytes[bytes.len() - half..]).trim(),
    )
}
