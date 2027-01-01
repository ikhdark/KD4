//! Owns what a client is told about the configuration files.

use std::fmt::Write as _;
use codex_config::ConfigLayerSource;
use codex_config::ConfigLayerStackOrdering;
use codex_core::config::Config;
use codex_app_server_protocol_types::ConfigWarningNotification;
use codex_app_server_protocol_types::TextPosition as AppTextPosition;
use codex_app_server_protocol_types::TextRange as AppTextRange;
use codex_config::ConfigLoadError;
use codex_config::TextRange as CoreTextRange;
use codex_core::ExecPolicyError;
use codex_core::check_execpolicy_for_warnings;

const RESTART_REQUIRED: &str =
    "These settings have changed since the server started and take effect when it starts again";

/// What is wrong with `config` at the moment. Load it without request overrides.
pub async fn collect_config_warnings(config: &Config) -> Vec<ConfigWarningNotification> {
    let mut warnings = Vec::new();
    if let Ok(Some(err)) = check_execpolicy_for_warnings(&config.config_layer_stack).await {
        warnings.push(exec_policy_config_warning(&err));
    }
    warnings.extend(project_config_warning(config));
    warnings.extend(
        config
            .startup_warnings
            .iter()
            .cloned()
            .chain(config.config_layer_stack.unknown_command_line_settings_warning())
            .map(plain_warning),
    );
    warnings
}

/// Names the settings that a running server read once, when they have changed since.
pub fn restart_required_warning(
    at_startup: &Config,
    now: &Config,
) -> Option<ConfigWarningNotification> {
    let changed = [
        ("sqlite_home", at_startup.sqlite_home != now.sqlite_home),
        ("chatgpt_base_url", at_startup.chatgpt_base_url != now.chatgpt_base_url),
        ("openai_base_url", at_startup.openai_base_url != now.openai_base_url),
        ("otel", at_startup.otel != now.otel),
        ("analytics", at_startup.analytics_enabled != now.analytics_enabled),
    ]
    .into_iter()
    .filter_map(|(name, changed)| changed.then_some(name))
    .collect::<Vec<_>>();
    (!changed.is_empty())
        .then(|| plain_warning(format!("{RESTART_REQUIRED}: {}.", changed.join(", "))))
}

fn plain_warning(summary: String) -> ConfigWarningNotification {
    ConfigWarningNotification {
        summary,
        details: None,
        path: None,
        range: None,
    }
}

fn project_config_warning(config: &Config) -> Option<ConfigWarningNotification> {
    let mut disabled_folders = Vec::new();

    for layer in config.config_layer_stack.get_layers(
        ConfigLayerStackOrdering::LowestPrecedenceFirst,
        /*include_disabled*/ true,
    ) {
        let ConfigLayerSource::Project { dot_codex_folder } = &layer.name else {
            continue;
        };
        let Some(disabled_reason) = &layer.disabled_reason else {
            continue;
        };
        disabled_folders.push((
            dot_codex_folder.as_path().display().to_string(),
            disabled_reason.clone(),
        ));
    }

    if disabled_folders.is_empty() {
        return None;
    }

    let mut message = concat!(
        "Project-local config, hooks, and exec policies are disabled in the following folders ",
        "until the project is trusted.\n",
    )
    .to_string();
    for (index, (folder, reason)) in disabled_folders.iter().enumerate() {
        let display_index = index + 1;
        let _ = writeln!(message, "    {display_index}. {folder}");
        let _ = writeln!(message, "       {reason}");
    }

    Some(plain_warning(message))
}

pub fn config_warning_from_error(err: &std::io::Error) -> ConfigWarningNotification {
    let location = config_error_location(err)
        .map(|(path, range)| (Some(path), Some(range)))
        .unwrap_or_default();
    error_warning(
        "The configuration is invalid; requests that need it are refused until it is corrected.",
        err,
        location,
    )
}

fn config_error_location(err: &std::io::Error) -> Option<(String, AppTextRange)> {
    let mut source = err.get_ref().map(|err| err as &(dyn std::error::Error + 'static));
    while let Some(error) = source {
        if let Some(err) = error.downcast_ref::<ConfigLoadError>() {
            let config_error = err.config_error();
            return Some((
                config_error.path.to_string_lossy().to_string(),
                app_text_range(&config_error.range),
            ));
        }
        source = error.source();
    }
    None
}

fn exec_policy_warning_location(err: &ExecPolicyError) -> (Option<String>, Option<AppTextRange>) {
    match err {
        ExecPolicyError::ParsePolicy { path, source } => {
            if let Some(location) = source.location() {
                return (Some(location.path), Some(app_text_range(&location.range)));
            }
            (Some(path.clone()), None)
        }
        _ => (None, None),
    }
}

pub fn exec_policy_config_warning(err: &ExecPolicyError) -> ConfigWarningNotification {
    error_warning(
        "Error parsing rules; custom rules not applied.",
        err,
        exec_policy_warning_location(err),
    )
}

fn error_warning(
    summary: impl Into<String>,
    err: &impl std::fmt::Display,
    (path, range): (Option<String>, Option<AppTextRange>),
) -> ConfigWarningNotification {
    ConfigWarningNotification {
        summary: summary.into(),
        details: Some(err.to_string()),
        path,
        range,
    }
}

fn app_text_range(range: &CoreTextRange) -> AppTextRange {
    AppTextRange {
        start: AppTextPosition {
            line: range.start.line,
            column: range.start.column,
        },
        end: AppTextPosition {
            line: range.end.line,
            column: range.end.column,
        },
    }
}
