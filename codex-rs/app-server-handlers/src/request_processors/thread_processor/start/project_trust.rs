//! Owns trusting the project that a new thread opens with write access.

use crate::request_processors::ConfigEditsBuilder;
use crate::request_processors::ConfigManager;
use crate::request_processors::ConfigOverrides;
use crate::request_processors::HashMap;
use crate::request_processors::JSONRPCErrorError;
use crate::request_processors::LOCAL_FS;
use crate::request_processors::Result;
use crate::request_processors::TomlValue;
use crate::request_processors::TrustLevel;
use crate::request_processors::config_errors::ConfigLoadResultExt;
use crate::request_processors::project_trust_key;
use crate::request_processors::resolve_root_git_project_for_trust;
use crate::request_processors::warn;

pub(super) async fn trust_requested_project(
    config_manager: &ConfigManager,
    config_overrides: Option<HashMap<String, serde_json::Value>>,
    typesafe_overrides: ConfigOverrides,
    requested_cwd: Option<std::path::PathBuf>,
    policy_generation: &mut u64,
    config: &mut codex_core::config::Config,
) -> Result<(), JSONRPCErrorError> {
    if requested_cwd.is_some()
        && config.active_project.trust_level.is_none()
        && config.explicit_permissions_trust_project
    {
        let trust_target = resolve_root_git_project_for_trust(LOCAL_FS.as_ref(), &config.cwd)
            .await
            .unwrap_or_else(|| config.cwd.clone());
        let current_cli_overrides = config_manager.current_cli_overrides();
        let cli_overrides_with_trust;
        // A directory outside any project (no root marker, git checkout or
        // project-local config) is trusted for this thread only. Persisting
        // it rewrites the user's config.toml for every scratch cwd and would
        // pre-approve project config created there later; upstream skips the
        // write for the same reason (`is_projectless`).
        let persisted = if config.config_layer_stack.is_projectless() {
            false
        } else if let Err(err) = ConfigEditsBuilder::for_config_path(&config.user_config_file_to_edit())
            .set_project_trust_level(trust_target.as_path(), TrustLevel::Trusted)
            .apply()
            .await
        {
            warn!(target: "codex_app_server_handlers::request_processors::thread_processor",
                "failed to persist trusted project state for {}; continuing with in-memory trust for this thread: {err}",
                trust_target.display()
            );
            false
        } else {
            true
        };
        let cli_overrides_for_reload = if !persisted {
            let mut project = toml::map::Map::new();
            project.insert(
                "trust_level".to_string(),
                TomlValue::String("trusted".to_string()),
            );
            let mut projects = toml::map::Map::new();
            projects.insert(
                project_trust_key(trust_target.as_path()),
                TomlValue::Table(project),
            );
            cli_overrides_with_trust = current_cli_overrides
                .iter()
                .cloned()
                .chain(std::iter::once((
                    "projects".to_string(),
                    TomlValue::Table(projects),
                )))
                .collect::<Vec<_>>();
            cli_overrides_with_trust.as_slice()
        } else {
            current_cli_overrides.as_slice()
        };

        if persisted {
            // The trust edit bypasses ConfigManager, and this reload repeats the
            // first load's cache key; without invalidation it returns pre-trust
            // config. The in-memory override changes the key, so it needs none.
            config_manager.invalidate_load_cache();
            *policy_generation = config_manager.policy_generation();
        }
        *config = config_manager
            .load_with_cli_overrides(
                cli_overrides_for_reload,
                config_overrides,
                typesafe_overrides,
                /*fallback_cwd*/ None,
            )
            .await
            .map_config_load_error()?;
    }
    Ok(())
}
