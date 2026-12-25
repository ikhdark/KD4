//! Owns expansion of a Cargo alias.

use std::collections::HashMap;

use super::configuration::CargoDirectories;
use super::configuration::env_value;
use super::rejection::rejected;

pub(super) struct AliasExpansion<'a> {
    pub(super) command: &'a [String],
    pub(super) parent: Option<&'a Self>,
}

/// The command after expansion, or `None` if the subcommand is not an alias.
pub(super) fn expand_alias(
    active: &AliasExpansion<'_>,
    args: &[String],
    subcommand_index: usize,
    subcommand: &str,
    env: &HashMap<String, String>,
    configured: &CargoDirectories,
) -> Result<Option<Vec<String>>, String> {
    let environment_key = format!(
        "CARGO_ALIAS_{}",
        subcommand.to_ascii_uppercase().replace('-', "_")
    );
    let alias = env_value(env, &environment_key)
        .map(|value| toml::Value::String(value.to_string()))
        .or_else(|| configured.aliases.get(subcommand).cloned());
    let Some(alias) = alias else {
        return Ok(None);
    };
    let words = match alias {
        // Cargo strings split on whitespace, not shell quoting. Arrays
        // are required to preserve a single argument containing spaces.
        toml::Value::String(value) => value
            .split_whitespace()
            .map(str::to_string)
            .collect::<Vec<_>>(),
        toml::Value::Array(values) => values
            .into_iter()
            .map(|value| {
                value
                    .as_str()
                    .map(str::to_string)
                    .ok_or_else(|| rejected("Cargo alias arguments must be strings."))
            })
            .collect::<Result<Vec<_>, _>>()?,
        _ => return Err(rejected("Cargo alias must be a string or string array.")),
    };
    if words.is_empty() {
        return Err(rejected("Cargo alias is empty."));
    }
    let mut expanded = active.command[..subcommand_index + 1].to_vec();
    expanded.extend(words);
    expanded.extend_from_slice(&args[subcommand_index + 1..]);
    // Detect cycles before descending through the wrapper depth limit.
    if std::iter::successors(Some(active), |entry| entry.parent)
        .any(|entry| entry.command == expanded.as_slice())
    {
        return Err(rejected("Cargo alias expansion cycle."));
    }
    Ok(Some(expanded))
}
