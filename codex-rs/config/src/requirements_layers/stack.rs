//! Requirements layers are composed in the same order as config layers: lowest
//! precedence first, highest precedence last. Most fields use the same
//! TOML-level merge policy as config: lower-priority layers provide defaults,
//! and higher-priority layers override scalar/list values while recursively
//! extending tables.
//!
//! A few fields carry domain-specific meaning that raw TOML replacement would
//! break:
//! - `remote_sandbox_config` is evaluated within each layer before merging.
//! - `rules.prefix_rules` append high-priority rules first.
//! - `hooks` append high-priority event groups first while failing closed on
//!   active managed-dir conflicts.
//! - `permissions.filesystem.deny_read` is a high-priority-first union across
//!   layers.

use crate::ConfigRequirementsToml;
use crate::ConfigRequirementsWithSources;
use crate::RequirementSource;
use crate::Sourced;
use crate::merge::merge_owned_config_values;
use std::cell::OnceCell;
use std::io;
use thiserror::Error;
use toml::Value as TomlValue;

use super::hooks::HookDirectoryField;
use super::hooks::HookMergeState;
use super::layer::ComposableRequirementsLayer;
use super::layer::RequirementsLayerEntry;
use super::permissions::DenyReadMergeState;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum RequirementsCompositionError {
    #[error("failed to parse requirements layer {layer_source}: {message}")]
    Parse {
        layer_source: RequirementSource,
        message: String,
    },
    #[error("failed to parse merged requirements: {message}")]
    ComposedParse { message: String },
    #[error(
        "failed to compose requirements field `{field}` between {existing_source} and {incoming_source}: {message}"
    )]
    Conflict {
        field: String,
        existing_source: RequirementSource,
        incoming_source: RequirementSource,
        message: String,
    },
}

impl From<RequirementsCompositionError> for io::Error {
    fn from(error: RequirementsCompositionError) -> Self {
        io::Error::new(io::ErrorKind::InvalidData, error)
    }
}

pub fn compose_requirements(
    layers: impl IntoIterator<Item = RequirementsLayerEntry>,
) -> Result<Option<ConfigRequirementsWithSources>, RequirementsCompositionError> {
    compose_requirements_with_hostname_resolver(layers, crate::host_name)
}

fn compose_requirements_with_hostname_resolver(
    layers: impl IntoIterator<Item = RequirementsLayerEntry>,
    hostname_resolver: impl Fn() -> Option<String>,
) -> Result<Option<ConfigRequirementsWithSources>, RequirementsCompositionError> {
    compose_requirements_with_hostname_resolver_and_hook_directory(
        layers,
        hostname_resolver,
        HookDirectoryField::current_platform(),
    )
}

fn compose_requirements_with_hostname_resolver_and_hook_directory(
    layers: impl IntoIterator<Item = RequirementsLayerEntry>,
    hostname_resolver: impl Fn() -> Option<String>,
    hook_directory_field: HookDirectoryField,
) -> Result<Option<ConfigRequirementsWithSources>, RequirementsCompositionError> {
    // Evaluate every layer in this composition against the same hostname while
    // keeping resolution lazy when no layer needs remote sandbox matching.
    let hostname = OnceCell::new();
    let cached_hostname_resolver = || hostname.get_or_init(&hostname_resolver).clone();
    let mut stack = RequirementsLayerStack::new(hook_directory_field);
    for layer in layers {
        stack.add_layer(layer, &cached_hostname_resolver)?;
    }
    stack.compose()
}

struct RequirementsLayerStack {
    layers: Vec<ComposableRequirementsLayer>,
    hook_directory_field: HookDirectoryField,
}

impl RequirementsLayerStack {
    fn new(hook_directory_field: HookDirectoryField) -> Self {
        Self {
            layers: Vec::new(),
            hook_directory_field,
        }
    }

    fn add_layer(
        &mut self,
        layer: RequirementsLayerEntry,
        hostname_resolver: &dyn Fn() -> Option<String>,
    ) -> Result<(), RequirementsCompositionError> {
        self.layers.push(ComposableRequirementsLayer::from_entry(
            layer,
            hostname_resolver,
        )?);
        Ok(())
    }

    fn compose(
        self,
    ) -> Result<Option<ConfigRequirementsWithSources>, RequirementsCompositionError> {
        let Self {
            mut layers,
            hook_directory_field,
        } = self;

        let mut merged_toml = TomlValue::Table(toml::map::Map::new());
        for layer in &mut layers {
            // Source attribution needs only top-level presence and whether the
            // last contributor was a table. Move the actual values into the
            // merge instead of cloning arbitrarily deep requirements trees.
            let layer_toml = std::mem::replace(&mut layer.regular_toml, TomlValue::Boolean(false));
            if let Some(table) = layer_toml.as_table() {
                layer.regular_toml = TomlValue::Table(
                    table.iter().map(|(key, value)| {
                        let shape = if value.is_table() {
                            TomlValue::Table(toml::map::Map::new())
                        } else {
                            TomlValue::Boolean(false)
                        };
                        (key.clone(), shape)
                    }).collect(),
                );
            }
            merge_owned_config_values(&mut merged_toml, layer_toml);
        }

        let requirements: ConfigRequirementsToml =
            merged_toml.try_into().map_err(|err: toml::de::Error| {
                RequirementsCompositionError::ComposedParse {
                    message: err.to_string(),
                }
            })?;
        let mut output = ConfigRequirementsWithSources::default();
        populate_merged_regular_fields_with_sources(&mut output, requirements, &layers);
        let mut rules = None;
        let mut hooks = HookMergeState::new(hook_directory_field);
        let mut hooks_output = None;
        let mut deny_read = DenyReadMergeState::default();
        let source_order = layers
            .iter()
            .rev()
            .map(|layer| layer.source.clone())
            .collect::<Vec<_>>();
        // Regular TOML fields are folded low-to-high like config. These custom
        // fields append or union values, so process them high-to-low to keep
        // priority order visible in the output.
        for layer in layers.into_iter().rev() {
            let domain_fields = layer.domain_fields;
            super::rules::merge(&mut rules, domain_fields.rules, &layer.source);
            hooks.merge(&mut hooks_output, domain_fields.hooks, &layer.source)?;
            deny_read.merge(domain_fields.deny_read, &layer.source);
        }
        output.rules = rules;
        output.hooks = hooks_output;
        deny_read.apply_to(&mut output.permissions);
        if let Some(permissions) = &mut output.permissions {
            // Regular profiles and additive deny paths are merged independently.
            // Restore their shared global priority rather than concatenating them.
            let contributing = match permissions.source.clone() {
                RequirementSource::Composite { sources } => sources,
                source => vec![source],
            };
            let ordered = match RequirementSource::composite(source_order) {
                RequirementSource::Composite { sources } => sources,
                source => vec![source],
            };
            permissions.source = RequirementSource::composite(
                ordered
                    .into_iter()
                    .filter(|source| contributing.contains(source)),
            );
        }

        let output_is_empty = output.is_empty();
        Ok((!output_is_empty).then_some(output))
    }
}

fn populate_merged_regular_fields_with_sources(
    output: &mut ConfigRequirementsWithSources,
    requirements: ConfigRequirementsToml,
    layers: &[ComposableRequirementsLayer],
) {
    macro_rules! set_sourced {
        ($field:ident, $keys:expr) => {
            if let Some(value) = $field {
                output.$field = Some(Sourced::new(
                    value,
                    source_for_top_level_keys(layers, $keys),
                ));
            }
        };
    }

    // Destructure without `..` so every new requirements field must choose
    // whether it belongs in the regular TOML merge path or in a special merger.
    let ConfigRequirementsToml {
        allowed_approval_policies,
        allowed_sandbox_modes,
        allowed_permission_profiles,
        default_permissions,
        remote_sandbox_config: _,
        allowed_web_search_modes,
        allow_managed_hooks_only,
        allow_appshots,
        allow_remote_control,
        computer_use,
        windows,
        feature_requirements,
        hooks: _,
        mcp_servers,
        plugins,
        marketplaces,
        apps,
        rules: _,
        enforce_residency,
        network,
        permissions,
        models,
    } = requirements;

    set_sourced!(allowed_approval_policies, &["allowed_approval_policies"]);
    set_sourced!(allowed_sandbox_modes, &["allowed_sandbox_modes"]);
    set_sourced!(
        allowed_permission_profiles,
        &["allowed_permission_profiles"]
    );
    set_sourced!(default_permissions, &["default_permissions"]);
    set_sourced!(allowed_web_search_modes, &["allowed_web_search_modes"]);
    set_sourced!(allow_managed_hooks_only, &["allow_managed_hooks_only"]);
    set_sourced!(allow_appshots, &["allow_appshots"]);
    set_sourced!(allow_remote_control, &["allow_remote_control"]);
    set_sourced!(computer_use, &["computer_use"]);
    set_sourced!(windows, &["windows"]);
    set_sourced!(feature_requirements, &["features", "feature_requirements"]);
    set_sourced!(mcp_servers, &["mcp_servers"]);
    set_sourced!(plugins, &["plugins"]);
    set_sourced!(marketplaces, &["marketplaces"]);
    set_sourced!(apps, &["apps"]);
    set_sourced!(enforce_residency, &["enforce_residency"]);
    set_sourced!(network, &["experimental_network"]);
    set_sourced!(permissions, &["permissions"]);
    set_sourced!(models, &["models"]);
}

fn source_for_top_level_keys(
    layers: &[ComposableRequirementsLayer],
    keys: &[&str],
) -> RequirementSource {
    let mut matching_layers = layers.iter().rev().filter_map(|layer| {
        top_level_value_for_keys(&layer.regular_toml, keys).map(|value| (&layer.source, value))
    });
    let Some((winning_source, winning_value)) = matching_layers.next() else {
        return RequirementSource::Unknown;
    };
    if !winning_value.is_table() {
        return winning_source.clone();
    }

    let mut lower_tables = matching_layers
        .filter_map(|(source, value)| value.is_table().then_some(source));
    let Some(second) = lower_tables.next() else {
        return winning_source.clone();
    };
    RequirementSource::composite(
        [winning_source, second].into_iter().chain(lower_tables).cloned(),
    )
}

fn top_level_value_for_keys<'a>(value: &'a TomlValue, keys: &[&str]) -> Option<&'a TomlValue> {
    let table = value.as_table()?;
    keys.iter().find_map(|key| table.get(*key))
}

pub(super) fn merge_output_source(existing: &mut RequirementSource, incoming: &RequirementSource) {
    if existing != incoming {
        existing.merge_lower_priority(incoming.clone());
    }
}

pub(super) fn composition_conflict(
    field: String,
    existing_source: RequirementSource,
    incoming_source: RequirementSource,
    message: impl Into<String>,
) -> RequirementsCompositionError {
    RequirementsCompositionError::Conflict {
        field,
        existing_source,
        incoming_source,
        message: message.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requirements_preserve_scalar_and_additive_provenance_after_owned_merge() {
        let layer = |id: &str| RequirementSource::EnterpriseManaged {
            id: id.to_string(),
            name: id.to_string(),
        };
        let low = layer("low");
        let high = layer("high");
        let output = compose_requirements([
            RequirementsLayerEntry::from_toml(
                low.clone(),
                r"
allow_remote_control = false
[permissions.custom]
description = 'original'
extends = ':workspace'
[permissions.filesystem]
deny_read = ['C:\private\low', 'C:\private\shared']
",
            ),
            RequirementsLayerEntry::from_toml(
                high.clone(),
                r"
allow_remote_control = true
[permissions.custom]
description = 'updated'
[permissions.filesystem]
deny_read = ['C:\private\high', 'C:\private\shared']
",
            ),
        ]).unwrap().unwrap();
        let remote = output.allow_remote_control.unwrap();
        assert_eq!(remote.source, high);
        assert!(remote.value);
        let permissions = output.permissions.unwrap();
        let profile = &permissions.value.profiles["custom"];
        assert_eq!(profile.description.as_deref(), Some("updated"));
        assert_eq!(profile.extends.as_deref(), Some(":workspace"));
        assert_eq!(
            permissions.source,
            RequirementSource::composite([high, low]),
        );
        let paths = permissions.value.filesystem.unwrap().deny_read.unwrap();
        assert_eq!(
            paths.iter().map(|path| path.as_str()).collect::<Vec<_>>(),
            vec![r"C:\private\high", r"C:\private\shared", r"C:\private\low"],
        );
    }
}
