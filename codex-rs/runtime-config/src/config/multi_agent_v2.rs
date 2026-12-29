//! Resolution and validation of multi-agent settings.

use codex_config::config_toml::ConfigToml;
use codex_features::MULTI_AGENT_V2_DEFAULT_MAX_CONCURRENT_THREADS_PER_SESSION;
use codex_features::MULTI_AGENT_V2_MIN_CONCURRENT_THREADS_PER_SESSION;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MultiAgentV2Config {
    pub max_concurrent_threads_per_session: usize,
}

impl MultiAgentV2Config {
    /// The root consumes one of the configured session slots.
    pub fn child_capacity(&self) -> usize {
        self.max_concurrent_threads_per_session.saturating_sub(1)
            .min(tokio::sync::Semaphore::MAX_PERMITS)
    }

    pub(super) fn validate(&self) -> std::io::Result<()> {
        if self.max_concurrent_threads_per_session
            < MULTI_AGENT_V2_MIN_CONCURRENT_THREADS_PER_SESSION
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!(
                    "features.multi_agent_v2.max_concurrent_threads_per_session must be at least {MULTI_AGENT_V2_MIN_CONCURRENT_THREADS_PER_SESSION}"
                ),
            ));
        }
        Ok(())
    }
}

pub(super) fn resolve_multi_agent_v2_config(config_toml: &ConfigToml) -> MultiAgentV2Config {
    MultiAgentV2Config {
        max_concurrent_threads_per_session: config_toml
            .features
            .as_ref()
            .and_then(|features| features.multi_agent_v2.as_ref())
            .and_then(|config| config.max_concurrent_threads_per_session)
            .unwrap_or(MULTI_AGENT_V2_DEFAULT_MAX_CONCURRENT_THREADS_PER_SESSION),
    }
}
