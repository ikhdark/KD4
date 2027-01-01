//! Owns the config overrides that keep read-only Git commands from running clean or process filters.

use crate::operations::GitCommandControl;
use crate::operations::read::git_diagnostic;
use crate::operations::read::read_git_command;

/// Selects the keys that can make Git run a filter.
pub(crate) const FILTER_KEY_PATTERN: &str = r"^filter\..*\.(clean|smudge|process|required)$";

/// The value that disables a key selected by [`FILTER_KEY_PATTERN`].
pub(crate) fn disabling_filter_value(key: &[u8]) -> Option<&'static str> {
    if key.ends_with(b".required") {
        Some("false")
    } else if [b".clean".as_slice(), b".smudge", b".process"].iter().any(|end| key.ends_with(end)) {
        Some("")
    } else {
        None
    }
}

/// Verbatim config entries that disable every configured clean/process filter
/// driver without running it, for `read_git_command_with`.
pub(crate) fn disabled_filter_config(
    root: &std::path::Path,
    control: &GitCommandControl,
) -> Result<Vec<(String, &'static str)>, String> {
    let output = read_git_command(
        root,
        &["config", "--null", "--name-only", "--get-regexp", FILTER_KEY_PATTERN],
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
            let value = disabling_filter_value(lower.as_bytes())?;
            lower.starts_with("filter.").then(|| (key.to_string(), value))
        })
        .collect())
}
