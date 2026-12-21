use super::parse_key_path;
use super::value_at_path;
use codex_config::ConfigLayerSource;
use codex_config::ConfigLayerStack;
use codex_config::ConfigLayerStackOrdering;
use serde_json::Value as JsonValue;
use serde_json::json;
use std::collections::BTreeMap;
use std::path::Path;
use toml::Value as TomlValue;

const REDACTED: &str = "[REDACTED]";

pub(super) fn parse_explain_paths(paths: &[String]) -> Result<BTreeMap<&str, Vec<String>>, String> {
    if !(1..=16).contains(&paths.len()) {
        return Err("explainPaths requires 1–16 paths".to_string());
    }
    paths
        .iter()
        .map(|path| parse_key_path(path).map(|segments| (path.as_str(), segments)))
        .collect()
}

/// Explain decisions only. Even losing/disabled layers may contain credentials;
/// never serialize their values, path-bearing source metadata, or versions.
pub(super) fn explain_config_paths(
    stack: &ConfigLayerStack,
    paths: &BTreeMap<&str, Vec<String>>,
    cwd: Option<&Path>,
) -> BTreeMap<String, JsonValue> {
    let layers = stack.get_layers(
        ConfigLayerStackOrdering::LowestPrecedenceFirst,
        /*include_disabled*/ true,
    );
    let mut traces = vec![(Vec::<JsonValue>::new(), None::<usize>); paths.len()];
    let mut effective = TomlValue::Table(toml::map::Map::new());

    for (ordinal, layer) in layers.into_iter().enumerate() {
        let disabled = layer.is_disabled();
        if !disabled {
            // Replay the production merge so ancestor and array replacements
            // remove earlier leaves, and mixed feature types normalize correctly.
            codex_config::merge_toml_values(&mut effective, &layer.config);
        }
        for (segments, (steps, winner)) in paths.values().zip(&mut traces) {
            let declared = value_at_path(&layer.config, segments);
            let state = if disabled {
                if declared.is_none() {
                    continue;
                }
                "disabled"
            } else {
                let present = value_at_path(&effective, segments).is_some();
                let next_winner = match (declared.is_some(), present, winner.is_some()) {
                    (true, true, _) => Some(steps.len()),
                    (_, false, true) => None,
                    _ => continue,
                };
                // A current leaf has a supplying step. A disabled layer never
                // changes it; a structural replacement clears it.
                if let Some(previous) = std::mem::replace(winner, next_winner) {
                    steps[previous]["state"] = json!("overridden");
                }
                if next_winner.is_some() { "won" } else { "removed" }
            };
            steps.push(json!({
                "layer": ordinal + 1,
                "source": provenance_layer_kind(&layer.name),
                "state": state,
                "value": declared.map(|value| provenance_value(segments, value)),
            }));
        }
    }

    paths
        .iter()
        .zip(traces)
        .map(|((path, segments), (mut steps, _))| {
            let (resolution, fallback) = match value_at_path(&effective, segments) {
                Some(value) if value.is_table() => {
                    // Tables can merge across layers; arrays are replaced by a single supplier.
                    for step in &mut steps {
                        if step["state"] == "won" || step["state"] == "overridden" {
                            step["state"] = json!("containerCandidate");
                        }
                    }
                    ("container", None)
                }
                Some(_) => ("layer", None),
                None if segments.as_slice() == ["sqlite_home"] => {
                    let cwd = cwd
                        .map(Path::to_path_buf)
                        .or_else(|| std::env::current_dir().ok());
                    match cwd {
                        Some(cwd) if codex_core::config::sqlite_home_environment_applies(&cwd) => {
                            ("environment", Some("CODEX_SQLITE_HOME"))
                        }
                        Some(_) => ("default", Some("codexHome")),
                        None => ("unresolved", None),
                    }
                }
                None if segments.as_slice() == ["log_dir"] => ("default", Some("codexHomeLog")),
                None => ("notConfigured", None),
            };
            if let Some(source) = fallback {
                steps.push(json!({"source": source, "state": "won", "value": REDACTED}));
            }
            (path.to_string(), json!({"resolution": resolution, "steps": steps}))
        })
        .collect()
}

fn provenance_value(segments: &[String], value: &TomlValue) -> JsonValue {
    // Only allowlisted scalar settings with the expected type can reach the response.
    match segments {
        [analytics, enabled] if analytics == "analytics" && enabled == "enabled" => {
            value.as_bool().map(JsonValue::from)
        }
        _ => None,
    }
    .unwrap_or_else(|| json!(REDACTED))
}

fn provenance_layer_kind(source: &ConfigLayerSource) -> &'static str {
    match source {
        ConfigLayerSource::Mdm { .. } => "mdm",
        ConfigLayerSource::System { .. } => "system",
        ConfigLayerSource::CloudBaseline { .. } => "cloudBaseline",
        ConfigLayerSource::EnterpriseManaged { .. } => "enterpriseManaged",
        ConfigLayerSource::CloudSystemOverlay { .. } => "cloudSystemOverlay",
        ConfigLayerSource::User { profile: Some(_), .. } => "userProfile",
        ConfigLayerSource::User { .. } => "user",
        ConfigLayerSource::Project { .. } => "project",
        ConfigLayerSource::SessionFlags => "sessionFlags",
        ConfigLayerSource::LegacyManagedConfigTomlFromFile { .. } => "legacyManagedConfig",
        ConfigLayerSource::LegacyManagedConfigTomlFromMdm => "legacyManagedMdm",
    }
}
