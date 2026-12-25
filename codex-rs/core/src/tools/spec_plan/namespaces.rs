//! Owns merging tools into described namespaces.

use std::collections::BTreeMap;

use codex_context_fragments::ModelContextBudget;
use codex_tools::ToolSpec;
use codex_tools::default_namespace_description;
use tracing::instrument;
use tracing::warn;

use crate::tools::registry::RegisteredTool;
use super::inventory::PlannedTools;

pub(super) fn apply_namespace_description_budget(planned_tools: &mut PlannedTools) {
    let mut namespace_order = Vec::new();
    let mut descriptions = BTreeMap::<String, String>::new();
    for spec in planned_tools
        .runtimes
        .iter()
        .map(RegisteredTool::spec)
    {
        let ToolSpec::Namespace(namespace) = spec else {
            continue;
        };
        if !descriptions.contains_key(&namespace.name) {
            namespace_order.push(namespace.name.clone());
            descriptions.insert(namespace.name.clone(), namespace.description.clone());
        } else if descriptions
            .get(&namespace.name)
            .is_some_and(|description| description.trim().is_empty())
            && !namespace.description.trim().is_empty()
        {
            descriptions.insert(namespace.name.clone(), namespace.description.clone());
        }
    }

    for namespace_name in &namespace_order {
        let Some(description) = descriptions.get_mut(namespace_name) else {
            unreachable!("collected namespace description");
        };
        if description.trim().is_empty() {
            *description = default_namespace_description(namespace_name);
        }
    }
    // Keep the authoritative guidance intact for lazy discovery and resolution.
    // Only the final model-visible projection applies the shared byte budget.

    for runtime in &mut planned_tools.runtimes {
        if let ToolSpec::Namespace(namespace) = runtime.spec()
            && let Some(description) = descriptions.get(&namespace.name)
            && &namespace.description != description
            && let ToolSpec::Namespace(namespace) = runtime.spec_mut()
        {
            namespace.description.clone_from(description);
        }
    }
}

pub(crate) fn apply_fair_description_budget(descriptions: &mut [String]) {
    if descriptions.is_empty() {
        return;
    }
    let mut budget = ModelContextBudget::default();
    let mut lengths = descriptions.iter().map(String::len).collect::<Vec<_>>();
    lengths.sort_unstable();
    let mut remaining_bytes = budget.remaining_bytes();
    let mut remaining_items = lengths.len();
    let mut per_item_cap = usize::MAX;
    for length in lengths {
        let fair_share = remaining_bytes / remaining_items;
        if length > fair_share {
            per_item_cap = fair_share;
            break;
        }
        remaining_bytes -= length;
        remaining_items -= 1;
    }

    for description in descriptions {
        *description = budget
            .take_up_to(description, per_item_cap)
            .unwrap_or_default()
            .into_owned();
    }
}

#[instrument(target = "codex_core::tools::spec_plan", level = "trace", skip_all, fields(tool_spec_count = specs.len()))]
pub(super) fn merge_into_namespaces(specs: Vec<ToolSpec>) -> Vec<ToolSpec> {
    let conflicts = conflicting_namespace_metadata(specs.iter());
    let mut merged_specs = Vec::with_capacity(specs.len());
    let mut namespace_indices = BTreeMap::<String, usize>::new();
    for spec in specs {
        match spec {
            ToolSpec::Namespace(mut namespace) => {
                if conflicts.contains(&namespace.name) {
                    continue;
                }
                if let Some(index) = namespace_indices.get(&namespace.name).copied() {
                    let ToolSpec::Namespace(existing_namespace) = &mut merged_specs[index] else {
                        unreachable!("namespace index must point to a namespace spec");
                    };
                    if existing_namespace.description.trim().is_empty()
                        && !namespace.description.trim().is_empty()
                    {
                        existing_namespace.description = namespace.description;
                    }
                    existing_namespace.tools.append(&mut namespace.tools);
                    continue;
                }

                namespace_indices.insert(namespace.name.clone(), merged_specs.len());
                merged_specs.push(ToolSpec::Namespace(namespace));
            }
            spec => merged_specs.push(spec),
        }
    }

    for spec in &mut merged_specs {
        let ToolSpec::Namespace(namespace) = spec else {
            continue;
        };

        namespace.sort_tools_by_name();

        if namespace.description.trim().is_empty() {
            namespace.description = default_namespace_description(&namespace.name);
        }
    }

    let namespace_indices = merged_specs
        .iter()
        .enumerate()
        .filter_map(|(index, spec)| matches!(spec, ToolSpec::Namespace(_)).then_some(index))
        .collect::<Vec<_>>();
    let mut descriptions = namespace_indices
        .iter()
        .map(|&index| match &merged_specs[index] {
            ToolSpec::Namespace(namespace) => namespace.description.clone(),
            _ => unreachable!("collected namespace index"),
        })
        .collect::<Vec<_>>();
    apply_fair_description_budget(&mut descriptions);
    for (index, description) in namespace_indices.into_iter().zip(descriptions) {
        let ToolSpec::Namespace(namespace) = &mut merged_specs[index] else {
            unreachable!("collected namespace index");
        };
        namespace.description = description;
    }

    merged_specs
}

pub(super) fn quarantine_conflicting_namespaces(planned: &mut PlannedTools) {
    let conflicts =
        conflicting_namespace_metadata(planned.runtimes.iter().map(RegisteredTool::spec));
    for name in &conflicts {
        planned.warnings.push(format!(
            "Namespace `{name}` was not loaded: conflicting descriptions."
        ));
    }
    let allowed =
        |spec: &ToolSpec| !matches!(spec, ToolSpec::Namespace(ns) if conflicts.contains(&ns.name));
    planned.runtimes.retain(|runtime| allowed(runtime.spec()));
}

fn conflicting_namespace_metadata<'a>(
    specs: impl IntoIterator<Item = &'a ToolSpec>,
) -> std::collections::BTreeSet<String> {
    let mut descriptions = BTreeMap::<&str, &str>::new();
    let mut conflicts = std::collections::BTreeSet::new();
    for spec in specs {
        if let ToolSpec::Namespace(namespace) = spec {
            let description = namespace.description.as_str();
            if description.trim().is_empty() {
                continue;
            }
            if descriptions
                .insert(&namespace.name, description)
                .is_some_and(|previous| previous != description)
            {
                conflicts.insert(namespace.name.clone());
            }
        }
    }
    conflicts
}
