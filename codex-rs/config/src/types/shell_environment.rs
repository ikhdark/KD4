//! Owns the [shell_environment_policy] table with its conversion into the runtime policy.

use std::collections::HashMap;

use codex_protocol::config_types::EnvironmentVariablePattern;
use codex_protocol::config_types::ShellEnvironmentPolicy;
use codex_protocol::config_types::ShellEnvironmentPolicyInherit;
use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;

/// Policy for building the `env` when spawning a process via shell-like tools.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Default, JsonSchema)]
#[schemars(deny_unknown_fields)]
pub struct ShellEnvironmentPolicyToml {
    /// Which variables a process starts with. Defaults to `all`.
    pub inherit: Option<ShellEnvironmentPolicyInherit>,

    /// When `false` (the default), inherited variables with KEY, SECRET or TOKEN
    /// in their name are removed.
    pub ignore_default_excludes: Option<bool>,

    /// Inherited variables to remove, by name. Patterns ignore case and may use
    /// `*` and `?`.
    pub exclude: Option<Vec<String>>,

    /// Variables to add or replace after `exclude` is applied.
    pub r#set: Option<HashMap<String, String>>,

    /// If not empty, only variables whose names match are kept, including those
    /// from `set`. Patterns ignore case and may use `*` and `?`.
    pub include_only: Option<Vec<String>>,
}

impl From<ShellEnvironmentPolicyToml> for ShellEnvironmentPolicy {
    fn from(toml: ShellEnvironmentPolicyToml) -> Self {
        let defaults = Self::default();
        let inherit = toml.inherit.unwrap_or(defaults.inherit);
        let ignore_default_excludes = toml
            .ignore_default_excludes
            .unwrap_or(defaults.ignore_default_excludes);
        let exclude = toml
            .exclude
            .unwrap_or_default()
            .into_iter()
            .map(|s| EnvironmentVariablePattern::new_case_insensitive(&s))
            .collect();
        let r#set = toml.r#set.unwrap_or_default();
        let include_only = toml
            .include_only
            .unwrap_or_default()
            .into_iter()
            .map(|s| EnvironmentVariablePattern::new_case_insensitive(&s))
            .collect();

        Self {
            inherit,
            ignore_default_excludes,
            exclude,
            r#set,
            include_only,
        }
    }
}
