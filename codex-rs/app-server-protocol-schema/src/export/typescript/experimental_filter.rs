//! Owns removal of experimental methods or fields from exported TypeScript.

use std::collections::HashMap;
use std::collections::HashSet;
use std::fs;
use std::path::Path;

use anyhow::Context;
use anyhow::Result;
use codex_app_server_protocol_types as types;
use types::experimental_fields;
use types::schema_support::EXPERIMENTAL_CLIENT_METHODS;
use types::schema_support::EXPERIMENTAL_SERVER_METHODS;
use types::schema_support::EXPERIMENTAL_SERVER_NOTIFICATION_METHODS;

use super::declaration_scanner::ScanState;
use super::declaration_scanner::find_top_level_brace_span;
use super::declaration_scanner::is_ident_char;
use super::declaration_scanner::parse_property;
use super::declaration_scanner::parse_property_name;
use super::declaration_scanner::parse_string_literal;
use super::declaration_scanner::split_top_level;
use super::declaration_scanner::split_top_level_multi;
use super::declaration_scanner::split_type_alias;
use super::declaration_scanner::strip_leading_block_comments;
use super::declaration_scanner::type_body_brace_span;
use super::declaration_scanner::type_declaration_start;
use super::super::experimental_method_types;
use super::ts_files_in_recursive;

fn remove_generated_type_files(
    out_dir: &Path,
    type_names: &HashSet<String>,
    extension: &str,
) -> Result<()> {
    for type_name in type_names {
        for subdir in ["", "v1", "v2"] {
            let path = if subdir.is_empty() {
                out_dir.join(format!("{type_name}.{extension}"))
            } else {
                out_dir
                    .join(subdir)
                    .join(format!("{type_name}.{extension}"))
            };
            if path.exists() {
                fs::remove_file(&path)
                    .with_context(|| format!("Failed to remove {}", path.display()))?;
            }
        }
    }
    Ok(())
}

pub(in crate::export) fn filter_experimental_ts(out_dir: &Path) -> Result<()> {
    let registered_fields = experimental_fields();
    let experimental_method_types = experimental_method_types();
    // Filter the generated method unions and types with `#[experimental(...)]` fields.
    for (file, methods) in [
        ("ClientRequest.ts", EXPERIMENTAL_CLIENT_METHODS),
        ("ServerRequest.ts", EXPERIMENTAL_SERVER_METHODS),
        ("ServerNotification.ts", EXPERIMENTAL_SERVER_NOTIFICATION_METHODS),
    ] {
        filter_method_union_ts(&out_dir.join(file), methods)?;
    }
    filter_experimental_type_fields_ts(out_dir, &registered_fields)?;
    remove_generated_type_files(out_dir, &experimental_method_types, "ts")?;
    Ok(())
}

/// Removes experimental methods from a generated request or notification union.
fn filter_method_union_ts(path: &Path, excluded: &[&str]) -> Result<()> {
    let content =
        fs::read_to_string(path).with_context(|| format!("Failed to read {}", path.display()))?;
    let content = filter_method_union_ts_contents(content, excluded)
        .with_context(|| format!("Failed to filter {}", path.display()))?;
    fs::write(path, content).with_context(|| format!("Failed to write {}", path.display()))?;
    Ok(())
}

fn filter_method_union_ts_contents(content: String, excluded: &[&str]) -> Result<String> {
    let (prefix, body, suffix) =
        split_type_alias(&content).context("cannot parse generated tagged union type alias")?;
    let excluded: HashSet<&str> = excluded
        .iter()
        .copied()
        .filter(|tag| !tag.is_empty())
        .collect();
    let filtered_arms: Vec<String> = split_top_level(&body, '|')
        .into_iter()
        .filter(|arm| {
            extract_method_from_arm(arm).is_none_or(|method| !excluded.contains(method.as_str()))
        })
        .collect();
    let new_body = if filtered_arms.is_empty() {
        "never".to_string()
    } else {
        filtered_arms.join(" | ")
    };
    Ok(prune_unused_type_imports(format!(
        "{prefix}{new_body}{suffix}"
    )))
}

/// Removes experimental properties from generated TypeScript type files.
fn filter_experimental_type_fields_ts(
    out_dir: &Path,
    experimental_fields: &[&'static types::ExperimentalField],
) -> Result<()> {
    let mut fields_by_type_name: HashMap<String, HashSet<String>> = HashMap::new();
    for field in experimental_fields {
        fields_by_type_name
            .entry(field.type_name.to_string())
            .or_default()
            .insert(field.field_name.to_string());
    }
    if fields_by_type_name.is_empty() {
        return Ok(());
    }

    for path in ts_files_in_recursive(out_dir)? {
        let Some(type_name) = path.file_stem().and_then(|stem| stem.to_str()) else {
            continue;
        };
        let Some(experimental_field_names) = fields_by_type_name.get(type_name) else {
            continue;
        };
        filter_experimental_fields_in_ts_file(&path, experimental_field_names)?;
    }

    Ok(())
}

fn filter_experimental_fields_in_ts_file(
    path: &Path,
    experimental_field_names: &HashSet<String>,
) -> Result<()> {
    let mut content =
        fs::read_to_string(path).with_context(|| format!("Failed to read {}", path.display()))?;
    content = filter_experimental_type_fields_ts_contents(content, experimental_field_names)?;
    fs::write(path, content).with_context(|| format!("Failed to write {}", path.display()))?;
    Ok(())
}

fn filter_experimental_type_fields_ts_contents(
    mut content: String,
    experimental_field_names: &HashSet<String>,
) -> Result<String> {
    let mut spans = Vec::new();
    let (open, close) = type_body_brace_span(&content)
        .context("cannot parse generated type with experimental fields")?;
    spans.push((open, close));
    let mut offset = close + 1;
    while let Some((open, close)) = find_top_level_brace_span(&content[offset..]) {
        spans.push((offset + open, offset + close));
        offset += close + 1;
    }
    // Work backwards so removing a field cannot invalidate subsequent offsets.
    for (open_brace, close_brace) in spans.into_iter().rev() {
        let inner = &content[open_brace + 1..close_brace];
        let filtered_fields: Vec<String> = split_top_level_multi(inner, &[',', ';'])
            .into_iter()
            .filter(|field| {
                let field = strip_leading_block_comments(field);
                parse_property_name(field)
                    .is_none_or(|name| !experimental_field_names.contains(name.as_str()))
            })
            .collect();
        content.replace_range(open_brace + 1..close_brace, &filtered_fields.join(", "));
    }
    Ok(prune_unused_type_imports(content))
}

fn prune_unused_type_imports(content: String) -> String {
    let Some((declaration, _)) = type_declaration_start(&content) else {
        return content;
    };
    let mut identifiers = HashSet::new();
    let mut state = ScanState::default();
    let mut start = None;
    let scope = &content[declaration..];
    for (index, ch) in scope
        .char_indices()
        .chain(std::iter::once((scope.len(), ' ')))
    {
        if !state.in_ignored_syntax() && is_ident_char(ch) {
            start.get_or_insert(index);
        } else if let Some(start) = start.take() {
            identifiers.insert(&scope[start..index]);
        }
        state.observe(ch);
    }
    let trailing_newline = content.ends_with('\n');
    let mut lines = Vec::new();
    for line in content.lines() {
        if let Some(type_name) = parse_imported_type_name(line)
            && !identifiers.contains(type_name)
        {
            continue;
        }
        lines.push(line);
    }

    let mut rewritten = lines.join("\n");
    if trailing_newline {
        rewritten.push('\n');
    }
    rewritten
}

fn parse_imported_type_name(line: &str) -> Option<&str> {
    let line = line.trim();
    let rest = line.strip_prefix("import type {")?;
    let (type_name, _) = rest.split_once("} from ")?;
    let type_name = type_name.trim();
    if type_name.is_empty() || type_name.contains(',') || type_name.contains(" as ") {
        return None;
    }
    Some(type_name)
}

fn extract_method_from_arm(arm: &str) -> Option<String> {
    let (open, close) = find_top_level_brace_span(arm)?;
    let inner = &arm[open + 1..close];
    for field in split_top_level(inner, ',') {
        let Some((name, value)) = parse_property(field.as_str()) else {
            continue;
        };
        if name != "method" {
            continue;
        }
        let value = value.trim_start();
        let (literal, _) = parse_string_literal(value)?;
        return Some(literal);
    }
    None
}
