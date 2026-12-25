//! Owns loading the configuration that doctor inspects.

use std::path::PathBuf;

use anyhow::Context;
use codex_arg0::Arg0DispatchPaths;
use codex_core::config::Config;
use codex_core::config::ConfigBuilder;
use codex_core::config::ConfigOverrides;
use codex_core::config::find_codex_home_async;
use codex_utils_cli::CliConfigOverrides;

use crate::RootOptions;

pub(super) async fn load_config(
    root_config_overrides: CliConfigOverrides,
    interactive: &RootOptions,
    arg0_paths: &Arg0DispatchPaths,
) -> anyhow::Result<Config> {
    load_config_for_home(
        root_config_overrides,
        interactive,
        arg0_paths,
        find_codex_home_async().await?.to_path_buf(),
    )
    .await
}

async fn load_config_for_home(
    root_config_overrides: CliConfigOverrides,
    interactive: &RootOptions,
    arg0_paths: &Arg0DispatchPaths,
    codex_home: PathBuf,
) -> anyhow::Result<Config> {
    let cli_kv_overrides = root_config_overrides
        .parse_overrides()
        .map_err(anyhow::Error::msg)?;

    let overrides = ConfigOverrides {
        ..config_overrides_from_interactive(interactive, arg0_paths)
    };
    ConfigBuilder::default()
        .codex_home(codex_home)
        .cli_overrides(cli_kv_overrides)
        .harness_overrides(overrides)
        .strict_config(interactive.strict_config)
        .build()
        .await
        .context("failed to load Codex config")
}

fn config_overrides_from_interactive(
    interactive: &RootOptions,
    arg0_paths: &Arg0DispatchPaths,
) -> ConfigOverrides {
    ConfigOverrides {
        model: interactive.model.clone(),
        cwd: interactive.cwd.clone(),
        approval_policy: interactive.approval_policy.map(Into::into),
        default_permissions: interactive.permissions.clone(),
        codex_self_exe: arg0_paths.codex_self_exe.clone(),
        additional_writable_roots: interactive.add_dir.clone(),
        ..Default::default()
    }
}
