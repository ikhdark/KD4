//! Owns resolving command-line options into the configuration exec runs with.

use std::path::Path;

use codex_config::ConfigLoadError;
use codex_config::LoaderOverrides;
use codex_config::config_toml::ConfigToml;
use codex_config::format_config_error_with_source;
use codex_core::config::load_bootstrap_config_toml;
use codex_utils_absolute_path::AbsolutePathBuf;

#[allow(clippy::print_stderr)]
pub(super) async fn load_bootstrap_config_or_exit(
    codex_home: &Path,
    cwd: AbsolutePathBuf,
    cli_kv_overrides: &[(String, codex_config::TomlValue)],
    loader_overrides: LoaderOverrides,
    strict_config: bool,
) -> ConfigToml {
    match load_bootstrap_config_toml(
        codex_home,
        cwd,
        cli_kv_overrides,
        loader_overrides,
        strict_config,
    )
    .await
    {
        Ok(config_toml) => config_toml,
        Err(err) => {
            let config_error = err
                .get_ref()
                .and_then(|err| err.downcast_ref::<ConfigLoadError>())
                .map(ConfigLoadError::config_error);
            if let Some(config_error) = config_error {
                eprintln!(
                    "Error loading config.toml:\n{}",
                    format_config_error_with_source(config_error).await
                );
            } else {
                eprintln!("Error loading config.toml: {err}");
            }
            std::process::exit(1);
        }
    }
}
