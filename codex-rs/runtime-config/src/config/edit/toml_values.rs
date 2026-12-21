use std::path::Path;

use codex_config::loader::project_trust_key;
use codex_config::new_implicit_table;
use codex_config::types::ToolSuggestDisabledTool;
use codex_config::types::ToolSuggestDiscoverableType;
use codex_protocol::config_types::TrustLevel;
use toml_edit::Array as TomlArray;
use toml_edit::DocumentMut;
use toml_edit::InlineTable;
use toml_edit::Item as TomlItem;
use toml_edit::Table as TomlTable;

pub(super) fn ensure_table_for_write(item: &mut TomlItem) -> Option<&mut TomlTable> {
    match item {
        TomlItem::Table(table) => Some(table),
        TomlItem::Value(value) => {
            if let Some(inline) = value.as_inline_table() {
                *item = TomlItem::Table(table_from_inline(inline));
                item.as_table_mut()
            } else {
                *item = TomlItem::Table(new_implicit_table());
                item.as_table_mut()
            }
        }
        TomlItem::None => {
            *item = TomlItem::Table(new_implicit_table());
            item.as_table_mut()
        }
        _ => None,
    }
}

pub(super) fn ensure_table_for_read(item: &mut TomlItem) -> Option<&mut TomlTable> {
    match item {
        TomlItem::Table(table) => Some(table),
        TomlItem::Value(value) => {
            let inline = value.as_inline_table()?;
            *item = TomlItem::Table(table_from_inline(inline));
            item.as_table_mut()
        }
        _ => None,
    }
}

fn table_from_inline(inline: &InlineTable) -> TomlTable {
    let mut table = new_implicit_table();
    for (key, value) in inline.iter() {
        let mut value = value.clone();
        let decor = value.decor_mut();
        decor.set_suffix("");
        table.insert(key, TomlItem::Value(value));
    }
    table
}

pub(super) fn parse_tool_suggest_disabled_tool(
    table: &impl toml_edit::TableLike,
) -> Option<ToolSuggestDisabledTool> {
    let kind = match table.get("type").and_then(TomlItem::as_str) {
        Some("connector") => ToolSuggestDiscoverableType::Connector,
        Some("plugin") => ToolSuggestDiscoverableType::Plugin,
        _ => return None,
    };
    let id = table.get("id").and_then(TomlItem::as_str)?;
    ToolSuggestDisabledTool {
        kind,
        id: id.to_string(),
    }
    .normalized()
}

pub(super) fn tool_suggest_disabled_tools_value(
    disabled_tools: &[ToolSuggestDisabledTool],
) -> TomlItem {
    let mut array = TomlArray::new();
    for disabled_tool in disabled_tools {
        let mut table = InlineTable::new();
        table.insert(
            "type",
            match disabled_tool.kind {
                ToolSuggestDiscoverableType::Connector => "connector",
                ToolSuggestDiscoverableType::Plugin => "plugin",
            }
            .into(),
        );
        table.insert("id", disabled_tool.id.clone().into());
        array.push(table);
    }
    TomlItem::Value(array.into())
}

pub(super) fn set_project_trust_level(
    doc: &mut DocumentMut,
    project_path: &Path,
    trust_level: TrustLevel,
) -> anyhow::Result<()> {
    // Ensure we render a human-friendly structure:
    //
    // [projects."/path/to/project"]
    // trust_level = "trusted" or "untrusted"
    //
    // rather than inline tables like:
    //
    // [projects]
    // "/path/to/project" = { trust_level = "trusted" }
    let project_key = project_trust_key(project_path);

    // Keep an existing parent table's formatting. New or converted parents
    // are implicit; the per-project entries below have explicit headers.
    {
        let root = doc.as_table_mut();
        let existing_projects = root.get("projects").cloned();
        if existing_projects.as_ref().is_none_or(|i| !i.is_table()) {
            let mut projects_tbl = new_implicit_table();

            // If there was an existing inline table, migrate its entries to explicit tables.
            if let Some(inline_tbl) = existing_projects.as_ref().and_then(|i| i.as_inline_table()) {
                for (k, v) in inline_tbl.iter() {
                    if let Some(inner_tbl) = v.as_inline_table() {
                        let new_tbl = inner_tbl.clone().into_table();
                        projects_tbl.insert(k, toml_edit::Item::Table(new_tbl));
                    }
                }
            }

            root.insert("projects", toml_edit::Item::Table(projects_tbl));
        }
    }
    let Some(projects_tbl) = doc["projects"].as_table_mut() else {
        return Err(anyhow::anyhow!(
            "projects table missing after initialization"
        ));
    };

    // Ensure the per-project entry is its own explicit table. If it exists but
    // is not a table (e.g., an inline table), replace it with an explicit table.
    let needs_proj_table = !projects_tbl.contains_key(project_key.as_str())
        || projects_tbl
            .get(project_key.as_str())
            .and_then(|i| i.as_table())
            .is_none();
    if needs_proj_table {
        let project_table = projects_tbl
            .get(project_key.as_str())
            .and_then(|item| item.as_inline_table())
            .map(|table| table.clone().into_table())
            .unwrap_or_default();
        projects_tbl.insert(project_key.as_str(), toml_edit::Item::Table(project_table));
    }
    let Some(proj_tbl) = projects_tbl
        .get_mut(project_key.as_str())
        .and_then(|i| i.as_table_mut())
    else {
        return Err(anyhow::anyhow!("project table missing for {project_key}"));
    };
    proj_tbl.set_implicit(false);
    proj_tbl["trust_level"] = toml_edit::value(trust_level.to_string());
    Ok(())
}
