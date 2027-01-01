//! Owns the display layout of the architecture survey.

use codex_protocol::ToolName;
use serde_json::Value;
use serde_json::json;

const PACKAGES_SHAPE: &str = "script: packages is an array of {name, path, builds_on, used_by, technologies, ...}";

pub(super) fn is_survey(tool: &ToolName, raw: &Value) -> bool {
    tool.namespace.is_none() && tool.name == SURVEY && raw["packages"].is_array()
}

pub(super) const SURVEY: &str = "architecture_survey";

/// 100 packages are about 80 KB. The script has them whole; a print shows how they are layered and
/// which of them have a problem.
pub(super) fn survey_table(printed: &mut Value) {
    let Some(packages) = printed["packages"].as_array() else { return };
    let rows = packages.iter().map(|package| json!([
        package["name"], package["depth"], package["used_by"].as_array().map_or(0, Vec::len), package["path"],
    ])).collect::<Vec<_>>();
    let unnamed = packages.iter()
        .filter(|package| package["unnamed_dependencies"].as_array().is_some_and(|names| !names.is_empty()))
        .map(|package| (package["name"].as_str().unwrap_or_default().to_owned(), package["unnamed_dependencies"].clone()))
        .collect::<serde_json::Map<_, _>>();
    printed["packages"] = json!({
        "display_only": PACKAGES_SHAPE, "columns": ["name", "depth", "used_by", "path"], "rows": rows,
    });
    if !unnamed.is_empty() {
        printed["unnamed_dependencies"] = Value::Object(unnamed);
    }
}