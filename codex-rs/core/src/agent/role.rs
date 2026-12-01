//! Agent-role lookup shared by spawn paths.
//!
//! New subagents use the generic runtime profile; role configs are not applied as config layers.
//! This module owns the default role name and role lookup for metadata such as nickname
//! candidates. It does not decide when to
//! spawn a sub-agent; the multi-agent tool handler owns that orchestration.

use crate::config::AgentRoleConfig;
use crate::config::Config;
use codex_config::config_toml::DEFAULT_AGENT_ROLE_DESCRIPTION;
use std::collections::BTreeMap;
use std::sync::LazyLock;

/// The role name used when a caller omits `agent_type`.
pub use codex_config::config_toml::DEFAULT_AGENT_ROLE_NAME as DEFAULT_ROLE_NAME;

pub(crate) fn resolve_role_config<'a>(
    config: &'a Config,
    role_name: &str,
) -> Option<&'a AgentRoleConfig> {
    config
        .agent_roles
        .get(role_name)
        .or_else(|| built_in::configs().get(role_name))
}

mod built_in {
    use super::*;

    /// Only the generic profile is available for new subagents. Historical task
    /// roles remain persisted task metadata, not selectable runtime profiles.
    pub(super) fn configs() -> &'static BTreeMap<String, AgentRoleConfig> {
        static CONFIG: LazyLock<BTreeMap<String, AgentRoleConfig>> = LazyLock::new(|| {
            BTreeMap::from([(
                DEFAULT_ROLE_NAME.to_string(),
                AgentRoleConfig {
                    description: Some(DEFAULT_AGENT_ROLE_DESCRIPTION.to_owned()),
                    config_file: None,
                    nickname_candidates: None,
                },
            )])
        });
        &CONFIG
    }
}
