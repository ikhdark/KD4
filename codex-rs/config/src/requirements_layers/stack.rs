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
//!   managed-dir conflicts.

use crate::ConfigRequirementsToml;
use crate::ConfigRequirementsWithSources;
use crate::RequirementSource;
use crate::Sourced;
use crate::merge::merge_owned_config_values;
use std::cell::OnceCell;
use std::io;
use thiserror::Error;
use toml::Value as TomlValue;

use super::hooks::HookMergeState;
use super::layer::ComposableRequirementsLayer;
use super::layer::RequirementsLayerEntry;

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
    // Evaluate every layer in this composition against the same hostname while
    // keeping resolution lazy when no layer needs remote sandbox matching.
    let hostname = OnceCell::new();
    let cached_hostname_resolver = || hostname.get_or_init(crate::host_name).clone();
    let mut stack = RequirementsLayerStack::default();
    for layer in layers {
        stack.add_layer(layer, &cached_hostname_resolver)?;
    }
    stack.compose()
}

#[derive(Default)]
struct RequirementsLayerStack {
    layers: Vec<ComposableRequirementsLayer>,
}

impl RequirementsLayerStack {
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
        let Self { mut layers } = self;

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
        let mut hooks = HookMergeState::default();
        let mut hooks_output = None;
        // Regular TOML fields are folded low-to-high like config. These custom
        // fields append values, so process them high-to-low to keep
        // priority order visible in the output.
        for layer in layers.into_iter().rev() {
            let domain_fields = layer.domain_fields;
            super::rules::merge(&mut rules, domain_fields.rules, &layer.source);
            hooks.merge(&mut hooks_output, domain_fields.hooks, &layer.source)?;
        }
        output.rules = rules;
        output.hooks = hooks_output;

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
        ($field:ident, $key:literal) => {
            if let Some(value) = $field {
                output.$field = Some(Sourced::new(
                    value,
                    source_for_top_level_key(layers, $key),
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
        allow_managed_hooks_only,
        allow_appshots,
        allow_remote_control,
        allow_chatgpt_login,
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

    set_sourced!(allowed_approval_policies, "allowed_approval_policies");
    set_sourced!(allowed_sandbox_modes, "allowed_sandbox_modes");
    set_sourced!(
        allowed_permission_profiles,
        "allowed_permission_profiles"
    );
    set_sourced!(default_permissions, "default_permissions");
    set_sourced!(allow_managed_hooks_only, "allow_managed_hooks_only");
    set_sourced!(allow_appshots, "allow_appshots");
    set_sourced!(allow_remote_control, "allow_remote_control");
    set_sourced!(allow_chatgpt_login, "allow_chatgpt_login");
    set_sourced!(computer_use, "computer_use");
    set_sourced!(windows, "windows");
    set_sourced!(feature_requirements, "features");
    set_sourced!(mcp_servers, "mcp_servers");
    set_sourced!(plugins, "plugins");
    set_sourced!(marketplaces, "marketplaces");
    set_sourced!(apps, "apps");
    set_sourced!(enforce_residency, "enforce_residency");
    set_sourced!(network, "experimental_network");
    set_sourced!(permissions, "permissions");
    set_sourced!(models, "models");
}

fn source_for_top_level_key(
    layers: &[ComposableRequirementsLayer],
    key: &str,
) -> RequirementSource {
    let mut matching_layers = layers.iter().rev().filter_map(|layer| {
        layer.regular_toml.get(key).map(|value| (&layer.source, value))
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
