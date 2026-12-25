//! Owns which configuration problems startup tells the client about.

use crate::startup::admission_window::AdmissionWindow;
use codex_app_server_config::config_warnings::exec_policy_config_warning;
use codex_app_server_config::config_warnings::project_config_warning;
use codex_app_server_protocol_types::ConfigWarningNotification;
use codex_core::check_execpolicy_for_warnings;
use codex_core::config::Config;
use std::io::Result as IoResult;

pub(crate) async fn collect_config_warnings(
    config: &Config,
    startup: &mut AdmissionWindow,
    config_warnings: &mut Vec<ConfigWarningNotification>,
) -> IoResult<()> {
    let execpolicy_warning = startup
        .admit(
            check_execpolicy_for_warnings(&config.config_layer_stack),
            "app-server exec-policy admission timed out",
        )
        .await?;
    if let Ok(Some(err)) = execpolicy_warning {
        config_warnings.push(exec_policy_config_warning(&err));
    }

    if let Some(warning) = project_config_warning(config) {
        config_warnings.push(warning);
    }
    for warning in &config.startup_warnings {
        config_warnings.push(ConfigWarningNotification {
            summary: warning.clone(),
            details: None,
            path: None,
            range: None,
        });
    }
    Ok(())
}
