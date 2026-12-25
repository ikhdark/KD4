use codex_core::config::Config;
use codex_features::FEATURES;
use codex_protocol::permissions::FileSystemSandboxKind;
use codex_protocol::permissions::NetworkSandboxPolicy;

use super::CheckHighlight;
use super::CheckStatus;
use super::DoctorCheck;
use crate::doctor::state::CODEX_HOME_LABEL;
use crate::doctor::state::LOG_DIR_LABEL;
use crate::doctor::state::SQLITE_HOME_LABEL;

// Labels of this check's details; the human report finds them by these.
pub(super) const CWD_LABEL: &str = "cwd";
pub(super) const MODEL_LABEL: &str = "model";
pub(super) const MCP_SERVERS_LABEL: &str = "mcp servers";
pub(super) const FEATURE_FLAGS_ENABLED_LABEL: &str = "feature flags enabled";
pub(super) const ENABLED_FEATURE_FLAGS_LABEL: &str = "enabled feature flags";
pub(super) const FEATURE_FLAG_OVERRIDES_LABEL: &str = "feature flag overrides";
pub(super) const CONFIG_TOML_LABEL: &str = "config.toml";
pub(super) const CONFIG_TOML_PARSE_LABEL: &str = "config.toml parse";
pub(super) const CONFIG_TOML_READ_LABEL: &str = "config.toml read";
pub(super) const APPROVAL_POLICY_LABEL: &str = "approval policy";
pub(super) const FILESYSTEM_SANDBOX_LABEL: &str = "filesystem sandbox";
pub(super) const NETWORK_SANDBOX_LABEL: &str = "network sandbox";

pub(super) fn config_check(config: &Config) -> DoctorCheck {
    let mut details = Vec::new();
    details.push(format!("{CODEX_HOME_LABEL}: {}", config.codex_home.display()));
    details.push(format!("{CWD_LABEL}: {}", config.cwd.display()));
    details.push(format!(
        "{MODEL_LABEL}: {}",
        config.model.as_deref().unwrap_or("<default>")
    ));
    details.push(format!("{LOG_DIR_LABEL}: {}", config.log_dir.display()));
    details.push(format!("{SQLITE_HOME_LABEL}: {}", config.sqlite_home.display()));
    details.push(format!("{MCP_SERVERS_LABEL}: {}", config.mcp_servers.get().len()));
    feature_flag_details(config, &mut details);
    config_toml_details(config, &mut details);

    let status = if config.startup_warnings.is_empty() {
        CheckStatus::Ok
    } else {
        push_startup_warning_counts(&mut details, &config.startup_warnings);
        details.extend(
            config
                .startup_warnings
                .iter()
                .map(|warning| format!("startup warning: {warning}")),
        );
        CheckStatus::Warning
    };

    DoctorCheck::new("config.load", "config", status, "config loaded").details(details)
}

fn push_startup_warning_counts(details: &mut Vec<String>, warnings: &[String]) {
    details.push(format!("startup warnings: {}", warnings.len()));
    for (label, needle) in [
        ("startup warning hooks", "hook"),
        ("startup warning plugins", "plugin"),
        ("startup warning MCP", "mcp"),
        ("startup warning deprecated", "deprecated"),
    ] {
        let count = warnings
            .iter()
            .filter(|warning| warning.to_ascii_lowercase().contains(needle))
            .count();
        details.push(format!("{label}: {count}"));
    }
}

fn feature_flag_details(config: &Config, details: &mut Vec<String>) {
    let features = config.features.get();
    let enabled_features = FEATURES
        .iter()
        .filter(|spec| features.enabled(spec.id))
        .map(|spec| spec.key)
        .collect::<Vec<_>>();
    let overrides = FEATURES
        .iter()
        .filter(|spec| features.enabled(spec.id) != spec.default_enabled)
        .map(|spec| format!("{}={}", spec.key, features.enabled(spec.id)))
        .collect::<Vec<_>>();
    details.push(format!("{FEATURE_FLAGS_ENABLED_LABEL}: {}", enabled_features.len()));
    details.push(format!(
        "{ENABLED_FEATURE_FLAGS_LABEL}: {}",
        display_list(&enabled_features)
    ));
    details.push(format!(
        "{FEATURE_FLAG_OVERRIDES_LABEL}: {}",
        display_list(&overrides)
    ));
}

fn config_toml_details(config: &Config, details: &mut Vec<String>) {
    let config_path = config.codex_home.join(codex_config::CONFIG_TOML_FILE);
    details.push(format!("{CONFIG_TOML_LABEL}: {}", config_path.display()));
    match std::fs::read_to_string(&config_path) {
        Ok(contents) => match toml::from_str::<toml::Value>(&contents) {
            Ok(_) => details.push(format!("{CONFIG_TOML_PARSE_LABEL}: ok")),
            Err(err) => details.push(format!("{CONFIG_TOML_PARSE_LABEL}: {err}")),
        },
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            details.push(format!("{CONFIG_TOML_LABEL}: missing"));
        }
        Err(err) => details.push(format!("{CONFIG_TOML_READ_LABEL}: {err}")),
    }
}

fn display_list<T: AsRef<str>>(items: &[T]) -> String {
    if items.is_empty() {
        "none".to_string()
    } else {
        items
            .iter()
            .map(AsRef::as_ref)
            .collect::<Vec<_>>()
            .join(", ")
    }
}

pub(super) fn sandbox_check(config: &Config) -> DoctorCheck {
    let mut details = Vec::new();
    details.push(format!(
        "{APPROVAL_POLICY_LABEL}: {:?}",
        config.permissions.approval_policy.value()
    ));
    let file_system_sandbox = config.permissions.file_system_sandbox_policy();
    details.push(format!("{FILESYSTEM_SANDBOX_LABEL}: {}", file_system_sandbox.kind));
    let network_sandbox = config.permissions.network_sandbox_policy();
    details.push(format!("{NETWORK_SANDBOX_LABEL}: {network_sandbox}"));
    let mut check = DoctorCheck::new(
        "sandbox.helpers",
        "sandbox",
        CheckStatus::Ok,
        "KD4 runs with full access; native sandbox helpers are not used",
    )
    .details(details);
    if file_system_sandbox.kind != FileSystemSandboxKind::Restricted
        || network_sandbox != NetworkSandboxPolicy::Restricted
    {
        check.highlight = Some(CheckHighlight::SandboxAccess);
    }
    check
}
