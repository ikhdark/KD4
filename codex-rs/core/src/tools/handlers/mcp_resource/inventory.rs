//! Owns the canonical JSON of resources returned by MCP servers.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::collections::BTreeSet;

use codex_mcp::McpServerCollection;
use rmcp::model::ListResourceTemplatesResult;
use rmcp::model::ListResourcesResult;
use rmcp::model::ReadResourceResult;
use serde::Serialize;
use serde_json::Value;

use crate::FunctionCallError;
use super::McpResourcePreviewPlan;

// Keep each wire key paired with its page and row type. Both projections
// consume the same canonical rows, cursors and collection diagnostics.
pub(super) struct Inventory<Page, Row> {
    key: &'static str,
    action: &'static str,
    rows: fn(&Page) -> &[Row],
    cursor: fn(&Page) -> Option<&str>,
    meta: fn(&Page) -> Option<&rmcp::model::MetaObject>,
}

pub(super) const RESOURCES: Inventory<ListResourcesResult, rmcp::model::Resource> = Inventory {
    key: "resources",
    action: "list MCP resources",
    rows: |page| &page.resources,
    cursor: |page| page.next_cursor.as_deref(),
    meta: |page| page.meta.as_ref(),
};

pub(super) const TEMPLATES: Inventory<ListResourceTemplatesResult, rmcp::model::ResourceTemplate> = Inventory {
    key: "resourceTemplates",
    action: "list MCP resource templates",
    rows: |page| &page.resource_templates,
    cursor: |page| page.next_cursor.as_deref(),
    meta: |page| page.meta.as_ref(),
};

/// The page of the one server that was asked, or why there is none.
pub(super) fn take_server_result<Page>(
    mut collection: McpServerCollection<Page>,
    server: &str,
    operation: &str,
) -> Result<Page, FunctionCallError> {
    collection.results.remove(server).ok_or_else(|| {
        let message = collection.errors.into_iter().find(|error| error.server == server)
            .map_or_else(|| format!("{operation} failed: no answer from '{server}'"), |error| error.message);
        FunctionCallError::RespondToModel(message)
    })
}

fn collection_page_error(meta: Option<&rmcp::model::MetaObject>) -> Option<&str> {
    meta.and_then(|meta| meta.get("codex/collectionError"))
        .and_then(Value::as_str)
}

fn canonical_collection_errors<'a, Page>(
    collection: &'a McpServerCollection<Page>,
    meta: impl Fn(&'a Page) -> Option<&'a rmcp::model::MetaObject>,
) -> Vec<Value> {
    // The live collector normally mirrors page errors in collection.errors.
    // Merge independently-provided metadata too, without displaying it twice.
    let mut errors: BTreeSet<_> = collection
        .errors
        .iter()
        .map(|error| (error.server.as_str(), Cow::Borrowed(error.message.as_str())))
        .collect();
    for (server, page) in &collection.results {
        if let Some(message) = collection_page_error(meta(page)) {
            // The aggregate bounds long warnings; keep the more informative
            // page message, without discarding other errors from this server.
            let summary = codex_mcp::McpServerCollectionError::summary(message);
            errors.remove(&(server.as_str(), Cow::Owned(summary)));
            errors.insert((server.as_str(), Cow::Borrowed(message)));
        }
    }
    errors
        .into_iter()
        .map(|(server, message)| serde_json::json!({"server": server, "message": message}))
        .collect()
}

fn add_all_servers_failed(canonical: &mut Value, action: &str, results_empty: bool) {
    if results_empty
        && canonical["errors"]
            .as_array()
            .is_some_and(|errors| !errors.is_empty())
    {
        canonical["error"] = Value::from(format!("Failed to {action} from every selected server"));
    }
}

impl<Page, Row: Serialize> Inventory<Page, Row> {
    pub(super) fn single(
        &self,
        server: &str,
        page: &Page,
    ) -> Result<(McpResourcePreviewPlan, Value), FunctionCallError> {
        let rows = (self.rows)(page)
            .iter()
            .map(|row| serialize_value_with_server(server, row))
            .collect::<Result<Vec<_>, _>>()?;
        let mut canonical = serde_json::json!({
            "server": server,
            (self.key): rows,
            "nextCursor": (self.cursor)(page),
        });
        if let Some(message) = collection_page_error((self.meta)(page)) {
            canonical["errors"] = serde_json::json!([{"server": server, "message": message}]);
        }
        Ok((McpResourcePreviewPlan::Inventory { key: self.key, aggregate: false }, canonical))
    }

    pub(super) fn all(
        &self,
        collection: &McpServerCollection<Page>,
    ) -> Result<(McpResourcePreviewPlan, Value), FunctionCallError> {
        let mut entries = collection.results.iter().collect::<Vec<_>>();
        entries.sort_by(|a, b| a.0.cmp(b.0));
        let mut rows = Vec::new();
        let mut next_cursors = BTreeMap::new();
        for (server, page) in entries {
            for row in (self.rows)(page) {
                rows.push(serialize_value_with_server(server, row)?);
            }
            if let Some(cursor) = (self.cursor)(page) {
                next_cursors.insert(server, cursor);
            }
        }
        let errors = canonical_collection_errors(collection, self.meta);
        let mut canonical = serde_json::json!({
            (self.key): rows,
            "nextCursors": next_cursors,
            "errors": errors,
        });
        add_all_servers_failed(&mut canonical, self.action, collection.results.is_empty());
        Ok((McpResourcePreviewPlan::Inventory { key: self.key, aggregate: true }, canonical))
    }
}

pub(super) fn canonical_read_resource(
    server: &str,
    uri: &str,
    result: &ReadResourceResult,
) -> Result<Value, FunctionCallError> {
    let mut canonical = serialize_value_with_server(server, result)?;
    canonical["uri"] = Value::from(uri);
    Ok(canonical)
}

fn serialize_value_with_server<T: Serialize>(
    server: &str,
    value: &T,
) -> Result<Value, FunctionCallError> {
    let mut value = serde_json::to_value(value).map_err(resource_serialization_error)?;
    let Value::Object(object) = &mut value else {
        return Err(resource_serialization_error("expected an object"));
    };
    object.insert("server".to_string(), Value::String(server.to_string()));
    Ok(value)
}

pub(super) fn resource_serialization_error(err: impl std::fmt::Display) -> FunctionCallError {
    FunctionCallError::RespondToModel(format!("failed to serialize MCP resource response: {err}"))
}
