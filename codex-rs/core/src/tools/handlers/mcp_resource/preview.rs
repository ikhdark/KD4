use std::collections::BTreeMap;
use std::collections::BTreeSet;

use codex_tools::ToolOutputProjectionJsonPointer;
use serde::Serialize;
use serde_json::Value;

use super::MAX_PREDETERMINED_MCP_RESOURCE_POINTERS;
use super::McpResourcePreviewPlan;

// The preview and artifact are projections of the same captured value. Charge each
// candidate at most once per representation and account for delimiters and the
// worst-case counter envelope before admitting any row.
struct PreviewBudget {
    remaining: usize,
}

impl PreviewBudget {
    fn take(&mut self, value: &impl Serialize) -> bool {
        // All inserted map fields are priced as [key,value], which bounds the
        // field's punctuation. An extra byte also covers the array comma.
        let Some(limit) = self.remaining.checked_sub(1) else {
            return false;
        };
        let Some(size) = encoded_size_at_most(value, limit) else {
            return false;
        };
        self.remaining -= size + 1;
        true
    }

    fn with_allowance(&mut self, allowance: usize, f: impl FnOnce(&mut Self)) {
        let allowance = allowance.min(self.remaining);
        let mut restricted = Self {
            remaining: allowance,
        };
        f(&mut restricted);
        self.remaining -= allowance - restricted.remaining;
    }
}

pub(super) fn encoded_size_at_most(value: &impl Serialize, remaining: usize) -> Option<usize> {
    struct SizeWriter(usize);
    impl std::io::Write for SizeWriter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0 = self.0.checked_sub(bytes.len()).ok_or_else(|| {
                std::io::Error::other("MCP preview candidate exceeds its remaining budget")
            })?;
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut writer = SizeWriter(remaining);
    serde_json::to_writer(&mut writer, value).ok()?;
    Some(remaining - writer.0)
}

#[derive(Default)]
pub(super) struct McpResourcePreview {
    pub(super) fields: serde_json::Map<String, Value>,
    pub(super) pointers: Vec<ToolOutputProjectionJsonPointer>,
    reduced: bool,
    omitted_metadata: usize,
}

impl McpResourcePreview {
    fn pointer(&mut self, key: &str, component: &str, field: Option<&str>) {
        if self.pointers.len() == MAX_PREDETERMINED_MCP_RESOURCE_POINTERS {
            return;
        }
        let escaped = component.replace('~', "~0").replace('/', "~1");
        let (id, pointer) = match field {
            Some(field) => (
                format!("mcp-resource:{key}:{component}:{field}"),
                format!("/{key}/{escaped}/{field}"),
            ),
            None => (
                format!("mcp-resource:{key}:{component}"),
                format!("/{key}/{escaped}"),
            ),
        };
        self.pointers
            .push(ToolOutputProjectionJsonPointer { id, pointer });
    }

    fn row_pointer(&mut self, key: &str, index: usize, field: Option<&str>) {
        self.reduced = true;
        if self.pointers.len() < MAX_PREDETERMINED_MCP_RESOURCE_POINTERS {
            self.pointer(key, &index.to_string(), field);
        }
    }

    fn copy_metadata(&mut self, canonical: &Value, budget: &mut PreviewBudget) {
        for key in ["error", "server", "uri", "nextCursor"] {
            let Some(value) = canonical.get(key).filter(|value| !value.is_null()) else {
                continue;
            };
            if budget.take(&(key, value)) {
                self.fields.insert(key.to_string(), value.clone());
            } else {
                self.omitted_metadata += 1;
            }
        }
        if let Some(cursors) = canonical.get("nextCursors").and_then(Value::as_object) {
            let mut visible = serde_json::Map::new();
            for (server, cursor) in cursors {
                if budget.take(&(server, cursor)) {
                    visible.insert(server.clone(), cursor.clone());
                } else {
                    self.omitted_metadata += 1;
                }
            }
            if !visible.is_empty() {
                self.fields
                    .insert("nextCursors".into(), Value::Object(visible));
            }
        }
    }

    fn copy_errors(&mut self, errors: &[Value], all_failed: bool, budget: &mut PreviewBudget) {
        let mut visible = Vec::new();
        for error in errors {
            if all_failed && visible.len() == 3 {
                break;
            }
            let (Some(server), Some(message)) =
                (error["server"].as_str(), error["message"].as_str())
            else {
                continue;
            };
            let candidate = serde_json::json!({
                "server": bounded_prefix(server, 128).as_ref(),
                "message": bounded_prefix(message, 256).as_ref(),
            });
            if !budget.take(&candidate) {
                continue;
            }
            self.reduced |= &candidate != error;
            visible.push(candidate);
        }
        let omitted = errors.len() - visible.len();
        if omitted > 0 {
            self.reduced = true;
            self.fields
                .insert("omittedErrorCount".into(), Value::from(omitted));
        }
        if !visible.is_empty() {
            self.fields.insert("errors".into(), Value::Array(visible));
        }
    }

    fn copy_inventory(
        &mut self,
        key: &str,
        entries: &[Value],
        single_server: bool,
        budget: &mut PreviewBudget,
    ) {
        let mut visible = Vec::new();
        let mut omitted_servers = BTreeSet::new();
        let mut visible_servers = BTreeSet::new();
        for (index, entry) in entries.iter().enumerate() {
            let Some(fields) = entry.as_object() else {
                self.row_pointer(key, index, None);
                continue;
            };
            if budget.remaining <= 1 {
                self.row_pointer(key, index, None);
                if !single_server && let Some(server) = fields.get("server").and_then(Value::as_str) {
                    omitted_servers.insert(server);
                }
                continue;
            }
            let candidate: BTreeMap<_, _> = fields
                .iter()
                .filter(|(name, _)| !single_server || name.as_str() != "server")
                .map(|(name, value)| (name.as_str(), value))
                .collect();
            if budget.take(&candidate) {
                if let Some(server) = candidate.get("server").and_then(|value| value.as_str()) {
                    visible_servers.insert(server);
                }
                visible.push(Value::Object(
                    candidate
                        .into_iter()
                        .map(|(name, value)| (name.to_string(), value.clone()))
                        .collect(),
                ));
                continue;
            }
            self.row_pointer(key, index, None);
            if let Some(compact) = fit_inventory_entry(&candidate, budget) {
                if let Some(server) = candidate.get("server").and_then(|value| value.as_str()) {
                    visible_servers.insert(server);
                }
                visible.push(compact);
            } else if !single_server && let Some(server) = entry["server"].as_str() {
                omitted_servers.insert(server);
            }
        }
        let omitted = entries.len() - visible.len();
        if omitted > 0 {
            self.fields
                .insert("omittedCount".into(), Value::from(omitted));
        }
        self.fields.insert(key.into(), Value::Array(visible));

        let mut remaining_servers = Vec::new();
        for server in omitted_servers.difference(&visible_servers) {
            if budget.take(&server) {
                remaining_servers.push(Value::from(*server));
            } else {
                self.omitted_metadata += 1;
            }
        }
        if !remaining_servers.is_empty() {
            self.fields
                .insert("remainingServers".into(), Value::Array(remaining_servers));
        }
    }

    fn copy_contents(&mut self, contents: &[Value], budget: &mut PreviewBudget) {
        // Preserve exact small results. Binary bodies are always opt-in.
        if contents.iter().all(|content| content.get("blob").is_none()) && budget.take(&contents) {
            self.fields.insert("contents".into(), Value::from(contents.to_vec()));
            return;
        }

        let mut visible = Vec::new();
        for (index, content) in contents.iter().enumerate() {
            if budget.remaining < 3 {
                break;
            }
            // Don't let an early large result consume the allowance for later
            // useful rows. Small rows still keep their original wire shape.
            let allowance = if index + 1 < contents.len() {
                budget.remaining / 2
            } else {
                budget.remaining
            };
            budget.with_allowance(allowance, |budget| {
                let shifted = visible.len() != index;
                if let Some(blob) = content.get("blob").and_then(Value::as_str) {
                    let mut compact = content_identity(content, budget.remaining).unwrap_or_default();
                    compact.insert("encodedBytes".into(), Value::from(blob.len()));
                    compact.insert("omitted".into(), Value::Bool(true));
                    compact.insert(
                        "blobPointer".into(),
                        Value::from(format!("/contents/{index}/blob")),
                    );
                    compact.insert("sourceIndex".into(), Value::from(index));
                    let compact = Value::Object(compact);
                    if budget.take(&compact) {
                        self.reduced = true;
                        visible.push(compact);
                    }
                    return;
                }
                if !shifted && budget.take(content) {
                    visible.push(content.clone());
                    return;
                }
                if shifted && let Some(row) = content.as_object() {
                    // Price without cloning potentially oversized content.
                    let source_index = Value::from(index);
                    let mut indexed: BTreeMap<&str, &Value> =
                        row.iter().map(|(key, value)| (key.as_str(), value)).collect();
                    indexed.insert("sourceIndex", &source_index);
                    if budget.take(&indexed) {
                        let mut row = row.clone();
                        row.insert("sourceIndex".into(), source_index);
                        visible.push(Value::Object(row));
                        return;
                    }
                }
                if let Some(text) = content.get("text").and_then(Value::as_str)
                    && let Some(compact) = fit_resource_text(content, index, text, budget)
                {
                    visible.push(compact);
                    self.reduced = true;
                }
            });
        }
        let omitted = contents.len() - visible.len();
        if omitted > 0 {
            self.reduced = true;
            self.fields
                .insert("omittedCount".into(), Value::from(omitted));
        }
        self.fields.insert("contents".into(), Value::Array(visible));
    }
}

fn fit_inventory_entry(
    entry: &BTreeMap<&str, &Value>,
    budget: &mut PreviewBudget,
) -> Option<Value> {
    // Never elide or shorten the selector or server identity. A resource that
    // cannot fit with those fields is skipped in favor of later useful rows.
    let identity = ["server", "uri", "uriTemplate", "name"];
    let mut compact: serde_json::Map<_, _> = identity
        .into_iter()
        .filter_map(|key| {
            entry.get(key).and_then(|value| {
                encoded_size_at_most(*value, budget.remaining)
                    .map(|_| (key.to_string(), (*value).clone()))
            })
        })
        .collect();
    if identity
        .into_iter()
        .any(|key| entry.contains_key(key) && !compact.contains_key(key))
    {
        return None;
    }
    let max_description = budget.remaining.saturating_div(2).min(160);
    if max_description >= 3
        && let Some(description) = entry.get("description").and_then(|value| value.as_str())
    {
        compact.insert(
            "description".into(),
            Value::from(bounded_prefix(description, max_description).as_ref()),
        );
        if budget.take(&compact) {
            return Some(Value::Object(compact));
        }
        compact.shift_remove("description");
    }
    budget.take(&compact).then_some(Value::Object(compact))
}

fn content_identity(content: &Value, limit: usize) -> Option<serde_json::Map<String, Value>> {
    let mut compact = serde_json::Map::new();
    let uri = content.get("uri")?;
    encoded_size_at_most(uri, limit)?;
    compact.insert("uri".into(), uri.clone());
    if let Some(mime_type) = content.get("mimeType")
        && encoded_size_at_most(mime_type, limit).is_some()
    {
        compact.insert("mimeType".into(), mime_type.clone());
    }
    Some(compact)
}

fn fit_resource_text(
    content: &Value,
    index: usize,
    text: &str,
    budget: &mut PreviewBudget,
) -> Option<Value> {
    let mut compact = content_identity(content, budget.remaining)?;
    compact.insert("sourceIndex".into(), Value::from(index));
    let identity_bytes = encoded_size_at_most(&compact, budget.remaining)?;
    let mut limit = budget.remaining.saturating_sub(identity_bytes + 11);
    while limit >= 3 {
        compact.insert(
            "text".into(),
            Value::from(bounded_prefix(text, limit).as_ref()),
        );
        if budget.take(&compact) {
            return Some(Value::Object(compact));
        }
        // Escapes can expand a byte as much as sixfold. Reduce geometrically,
        // so fitting the one bounded preview never rescans accumulated rows.
        limit /= 2;
    }
    None
}

fn bounded_prefix(text: &str, max_bytes: usize) -> std::borrow::Cow<'_, str> {
    if text.len() <= max_bytes {
        return text.into();
    }
    if max_bytes < 3 {
        return "".into();
    }
    let byte_end = text.floor_char_boundary(max_bytes - 3);
    format!("{}…", &text[..byte_end]).into()
}

pub(super) fn project_mcp_resource_result(
    canonical: &Value,
    plan: McpResourcePreviewPlan,
    max_bytes: usize,
) -> McpResourcePreview {
    let (key, all_servers) = match plan {
        McpResourcePreviewPlan::Inventory { key, aggregate } => (key, aggregate),
        McpResourcePreviewPlan::Read => ("contents", false),
    };
    let rows = canonical[key]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    let errors = canonical["errors"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    let cursor_count = canonical["nextCursors"]
        .as_object()
        .map_or(0, serde_json::Map::len);
    let mut reserve = serde_json::json!({"truncated": true});
    reserve[key] = serde_json::json!([]);
    if !rows.is_empty() {
        reserve["omittedCount"] = Value::from(rows.len());
    }
    if !errors.is_empty() {
        reserve["errors"] = serde_json::json!([]);
        reserve["omittedErrorCount"] = Value::from(errors.len());
    }
    if all_servers && !rows.is_empty() {
        reserve["remainingServers"] = serde_json::json!([]);
    }
    if cursor_count > 0 {
        reserve["nextCursors"] = serde_json::json!({});
    }
    // Five singleton fields (including opaque read metadata), every cursor,
    // and at most one omitted server name per row may contribute to the count.
    reserve["omittedMetadataCount"] = Value::from(
        5usize
            .saturating_add(cursor_count)
            .saturating_add(rows.len()),
    );
    let mut preview = McpResourcePreview::default();
    let Some(envelope_bytes) = encoded_size_at_most(&reserve, max_bytes) else {
        preview.fields.insert("truncated".into(), Value::Bool(true));
        return preview;
    };
    let mut budget = PreviewBudget {
        remaining: max_bytes - envelope_bytes,
    };
    budget.with_allowance((max_bytes / 4).min(8192), |budget| {
        preview.copy_metadata(canonical, budget);
        preview.copy_errors(errors, canonical.get("error").is_some(), budget);
    });
    if key == "contents" {
        // Root metadata is preserved in the artifact, not sent by default.
        preview.omitted_metadata += usize::from(canonical.get("_meta").is_some());
        preview.copy_contents(rows, &mut budget);
    } else {
        preview.copy_inventory(key, rows, !all_servers, &mut budget);
    }
    if preview.omitted_metadata > 0 {
        preview.fields.insert(
            "omittedMetadataCount".into(),
            Value::from(preview.omitted_metadata),
        );
    }
    if preview.reduced || preview.omitted_metadata > 0 {
        preview.fields.insert("truncated".into(), Value::Bool(true));
    }
    preview
}
