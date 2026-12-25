//! Owns which settings a running session keeps when the configuration on disk changes.

use codex_config::ConfigLayerSource;
use codex_config::ConfigLayerStack;
use codex_config::ConfigLayerStackOrdering;
use codex_config::config_toml::ConfigToml;
use codex_exec_server::LOCAL_FS;
use toml::Value as TomlValue;

use crate::config::Config;
use crate::config::loading::ConfigOverrides;

impl Config {
    pub fn has_inherited_reasoning_effort(&self) -> bool {
        self.config_layer_stack.layers_high_to_low().iter()
            .find(|layer| layer.config.get("model_reasoning_effort").is_some())
            .is_some_and(|layer| layer.name.precedence() < ConfigLayerSource::SessionFlags.precedence())
    }

    /// Typed model selections replace the merged model; RPC config and CLI
    /// overrides share the session layer. Only lower-priority defaults may
    /// be reconsidered when the selected model differs from the saved one.
    pub fn inherits_reasoning_effort_for_model(&self, model: &str) -> bool {
        if !self.has_inherited_reasoning_effort() {
            return false;
        }
        let layers = self.config_layer_stack.layers_high_to_low();
        let saved_model = layers.iter()
            .filter(|layer| !is_session_layer(&layer.name))
            .find_map(|layer| layer.config.get("model").and_then(TomlValue::as_str));
        saved_model != Some(model)
    }

    pub async fn rebuild_preserving_session_layers(
        &self,
        refreshed_config: &Config,
    ) -> std::io::Result<Self> {
        let baseline = if self.config_lock_toml.is_some() { self } else { refreshed_config };
        let mut layers = baseline
            .config_layer_stack
            .get_layers(
                ConfigLayerStackOrdering::LowestPrecedenceFirst,
                /*include_disabled*/ true,
            )
            .into_iter()
            .filter(|layer| !is_session_layer(&layer.name))
            .cloned()
            .collect::<Vec<_>>();
        layers.extend(
            self.config_layer_stack
                .get_layers(
                    ConfigLayerStackOrdering::LowestPrecedenceFirst,
                    /*include_disabled*/ true,
                )
                .into_iter()
                .filter(|layer| is_session_layer(&layer.name))
                .cloned(),
        );
        layers.sort_by_key(|layer| layer.name.precedence());

        let config_layer_stack = ConfigLayerStack::new(
            layers,
            refreshed_config.config_layer_stack.requirements().clone(),
            refreshed_config
                .config_layer_stack
                .requirements_toml()
                .clone(),
        )?
        .with_project_discovery_from(&refreshed_config.config_layer_stack)
        .with_user_and_project_exec_policy_rules_ignored(
            refreshed_config
                .config_layer_stack
                .ignore_user_and_project_exec_policy_rules(),
        );
        let cfg: ConfigToml = config_layer_stack
            .effective_config()
            .try_into()
            .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
        let mut rebuilt = Self::load_config_with_layer_stack(
            LOCAL_FS.as_ref(),
            cfg,
            ConfigOverrides {
                cwd: Some(self.cwd.to_path_buf()),
                ..self.session_config_overrides.as_ref().clone()
            },
            self.persisted_permission_profile.clone(),
            refreshed_config.codex_home.clone(),
            config_layer_stack,
            /*ignore_project_config*/ false,
        )
        .await?;
        if self.config_lock_toml.is_some() {
            rebuilt.config_lock_toml = self.config_lock_toml.clone();
            rebuilt.config_lock_allow_codex_version_mismatch =
                self.config_lock_allow_codex_version_mismatch;
            rebuilt.config_lock_save_fields_resolved_from_model_catalog =
                self.config_lock_save_fields_resolved_from_model_catalog;
            rebuilt.config_lock_user_config_file = refreshed_config
                .writable_user_config_file()
                .or(self.config_lock_user_config_file.as_ref())
                .cloned();
        }
        Ok(rebuilt)
    }
}

fn is_session_layer(source: &ConfigLayerSource) -> bool {
    matches!(source, ConfigLayerSource::SessionFlags)
}
