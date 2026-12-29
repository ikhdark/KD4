//! Owns loading the configuration that doctor inspects.

use anyhow::Context;
use codex_core::config::Config;
use codex_core::config::ConfigBuilder;
use codex_core::config::ConfigOverrides;
use codex_core::config::find_codex_home_async;
use codex_utils_cli::CliConfigOverrides;

use crate::RootOptions;

pub(super) async fn load_config(
    root_config_overrides: CliConfigOverrides,
    interactive: &RootOptions,
) -> anyhow::Result<Config> {
    let codex_home = find_codex_home_async().await?.to_path_buf();
    let cli_kv_overrides = root_config_overrides
        .parse_overrides()
        .map_err(anyhow::Error::msg)?;
    ConfigBuilder::default()
        .codex_home(codex_home)
        .cli_overrides(cli_kv_overrides)
        .harness_overrides(config_overrides_from_interactive(interactive))
        .strict_config(interactive.strict_config)
        .build()
        .await
        .context("failed to load Codex config")
}

fn config_overrides_from_interactive(interactive: &RootOptions) -> ConfigOverrides {
    ConfigOverrides {
        model: interactive.model.clone(),
        cwd: interactive.cwd.clone(),
        approval_policy: interactive.approval_policy.map(Into::into),
        default_permissions: interactive.permissions.clone(),
        additional_writable_roots: interactive.add_dir.clone(),
        ..Default::default()
    }
}
