//! Names the terminal for the User-Agent header. Only reads the environment;
//! it must not execute helpers selected by an untrusted PATH.

use std::sync::OnceLock;

/// Returns a sanitized terminal identifier for User-Agent strings.
pub fn user_agent() -> String {
    static USER_AGENT: OnceLock<String> = OnceLock::new();
    USER_AGENT
        .get_or_init(|| sanitize_header_value(detect_terminal()))
        .clone()
}

/// Explicit identifiers come first, so `TERM_PROGRAM` can mask later probes
/// (for example `WT_SESSION`); `TERM` is the capability fallback.
fn detect_terminal() -> String {
    if let Some(program) = var_non_empty("TERM_PROGRAM") {
        return match var_non_empty("TERM_PROGRAM_VERSION") {
            Some(version) => format!("{program}/{version}"),
            None => program,
        };
    }
    if let Some(version) = var_non_empty("WEZTERM_VERSION") {
        return format!("WezTerm/{version}");
    }
    let term = var_non_empty("TERM");
    if var_non_empty("ALACRITTY_SOCKET").is_some()
        || var_non_empty("ALACRITTY_LOG").is_some()
        || term.as_deref() == Some("alacritty")
    {
        return "Alacritty".to_string();
    }
    if var_non_empty("WT_SESSION").is_some() {
        return "WindowsTerminal".to_string();
    }
    term.unwrap_or_else(|| "unknown".to_string())
}

fn var_non_empty(name: &str) -> Option<String> {
    match std::env::var(name) {
        Ok(value) => (!value.trim().is_empty()).then_some(value),
        Err(std::env::VarError::NotPresent) => None,
        Err(std::env::VarError::NotUnicode(_)) => {
            tracing::warn!("failed to read env var {name}: value not valid UTF-8");
            None
        }
    }
}

/// Replaces characters that are invalid in User-Agent header values.
fn sanitize_header_value(value: String) -> String {
    value.replace(
        |c: char| !(c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '/')),
        "_",
    )
}
