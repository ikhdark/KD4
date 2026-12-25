//! Owns the config overrides that keep read-only Git commands from running clean or process filters.

use crate::operations::GitCommandControl;
use crate::operations::read::git_diagnostic;
use crate::operations::read::read_git_command;

/// Verbatim config entries that disable every configured clean/process filter
/// driver without running it, for `read_git_command_with`.
pub(crate) fn disabled_filter_config(
    root: &std::path::Path,
    control: &GitCommandControl,
) -> Result<Vec<(String, &'static str)>, String> {
    let output = read_git_command(
        root,
        &["config", "--null", "--name-only", "--get-regexp", r"^filter\..*\.(clean|process|required)$"],
        1024 * 1024,
        control,
    )?;
    if output.status.code() == Some(1) && output.stdout.is_empty() && output.stderr.is_empty() {
        return Ok(Vec::new());
    }
    if !output.status.success() {
        return Err(format!("cannot discover Git filters: {}", git_diagnostic(&output.stderr)));
    }
    let keys = String::from_utf8(output.stdout).map_err(|_| "Git filter keys must be UTF-8")?;
    if !keys.is_empty() && !keys.ends_with('\0') {
        return Err("Git filter key list is not NUL-terminated".into());
    }
    Ok(keys
        .split_terminator('\0')
        .filter_map(|key| {
            let lower = key.to_ascii_lowercase();
            let value = if lower.ends_with(".required") {
                "false"
            } else if lower.ends_with(".clean") || lower.ends_with(".process") {
                ""
            } else {
                return None;
            };
            lower.starts_with("filter.").then(|| (key.to_string(), value))
        })
        .collect())
}
