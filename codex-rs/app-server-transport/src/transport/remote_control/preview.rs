//! Display-only Remote previews. Never mutate the stored or Desktop history.

use crate::outgoing_message::OutgoingMessage;
use codex_app_server_protocol_types::DynamicToolCallOutputContentItem;
use codex_app_server_protocol_types::ServerNotification;
use codex_app_server_protocol_types::ThreadItem;
use serde_json::Value;

pub const REMOTE_PREVIEW_FIELD_BYTES: usize = 8 * 1024;
const RESPONSE_TEXT_BYTES: usize = 4 * 1024 * 1024;
const NOTICE_TEXT_BYTES: usize = 64 * 1024;
const FIELD_MARKER_PREFIX: &str = "\n[Phone preview: ";
const FIELD_MARKER_SUFFIX: &str =
    " bytes omitted; full output remains in Desktop and saved history.]";
const AGGREGATE_MARKER: &str =
    "\n[Phone preview: additional text omitted; full output remains in Desktop and saved history.]";

type TextVisitor<'a> = dyn FnMut(&mut String) + 'a;

fn utf8_prefix(value: &str, mut end: usize) -> usize {
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    end
}

/// Return the retained source bytes and total preview bytes, including any marker.
fn field_size(value: &str, remaining: usize) -> (usize, usize) {
    let limit = REMOTE_PREVIEW_FIELD_BYTES.min(remaining);
    if value.len() <= limit {
        return (value.len(), value.len());
    }
    // Keep the established per-field prefix and count when that preview fits.
    let end = utf8_prefix(value, limit.saturating_sub(128));
    let digits = (value.len() - end).ilog10() as usize + 1;
    (
        end,
        end + FIELD_MARKER_PREFIX.len() + digits + FIELD_MARKER_SUFFIX.len(),
    )
}

fn preview(limit: usize, mut visit: impl FnMut(&mut TextVisitor<'_>)) {
    // Do not reserve marker space on pages where every existing field preview
    // fits. This pass only visits allowlisted strings and never clones them.
    let mut available = Some(limit);
    let mut needs_preview = false;
    visit(&mut |value| {
        if let Some(remaining) = available {
            let (end, bytes) = field_size(value, remaining);
            needs_preview |= end < value.len();
            available = remaining.checked_sub(bytes);
        }
    });
    if !needs_preview {
        return;
    }

    let mut marker = available.is_none().then_some(AGGREGATE_MARKER);
    let mut remaining = limit - marker.map_or(0, str::len);
    visit(&mut |value| {
        let (end, bytes) = field_size(value, remaining);
        if bytes <= remaining {
            remaining -= bytes;
            let omitted = value.len() - end;
            if omitted != 0 {
                value.truncate(end);
                value.push_str(&format!(
                    "{FIELD_MARKER_PREFIX}{omitted}{FIELD_MARKER_SUFFIX}"
                ));
                value.shrink_to_fit();
            }
        } else if let Some(marker) = marker.take() {
            // Use one existing text slot for the container-wide notice rather
            // than adding a marker to every subsequent field or changing shape.
            let end = utf8_prefix(
                value,
                remaining.min(REMOTE_PREVIEW_FIELD_BYTES - marker.len()),
            );
            value.truncate(end);
            value.push_str(marker);
            value.shrink_to_fit();
            remaining = 0;
        } else {
            *value = String::new();
        }
    });
}

fn field(value: &mut Value, name: &str, visit: &mut TextVisitor<'_>) {
    if let Some(Value::String(value)) = value.get_mut(name) {
        visit(value);
    }
}

fn content(parts: &mut [Value], visit: &mut TextVisitor<'_>) {
    for part in parts {
        match part.get("type").and_then(Value::as_str) {
            Some("text" | "inputText") => field(part, "text", visit),
            Some("resource") => {
                if let Some(resource) = part.get_mut("resource") {
                    field(resource, "text", visit);
                }
            }
            // Keep image data, resource identities and other typed blocks valid.
            _ => {}
        }
    }
}

fn item(value: &mut Value, visit: &mut TextVisitor<'_>) {
    match value.get("type").and_then(Value::as_str) {
        Some("commandExecution") => {
            for name in ["aggregatedOutput", "stdout", "stderr"] {
                field(value, name, visit);
            }
        }
        Some("fileChange") => {
            if let Some(changes) = value.get_mut("changes").and_then(Value::as_array_mut) {
                for change in changes {
                    field(change, "diff", visit);
                }
            }
        }
        Some("dynamicToolCall") => {
            if let Some(parts) = value.get_mut("contentItems").and_then(Value::as_array_mut) {
                content(parts, visit);
            }
        }
        Some("mcpToolCall") => {
            if let Some(parts) = value
                .pointer_mut("/result/content")
                .and_then(Value::as_array_mut)
            {
                content(parts, visit);
            }
        }
        // User/assistant text, identities, arguments, statuses and errors are exact.
        _ => {}
    }
}

fn page(value: &mut Value, visit: &mut TextVisitor<'_>) {
    if let Some(rows) = value.as_array_mut() {
        for row in rows {
            if let Some(items) = row.get_mut("items") {
                page(items, visit);
            } else {
                item(row, visit);
            }
        }
    }
}

pub(super) fn response(result: &mut Value) {
    preview(RESPONSE_TEXT_BYTES, |visit| {
        // Only public history containers, not arbitrary RPC result objects.
        for path in [
            "/thread/turns",
            "/turn/items",
            "/initialTurnsPage/data",
            "/data",
        ] {
            if let Some(rows) = result.pointer_mut(path) {
                page(rows, visit);
            }
        }
    });
}

fn typed_item(value: &mut ThreadItem, visit: &mut TextVisitor<'_>) {
    match value {
        ThreadItem::CommandExecution {
            aggregated_output,
            stdout,
            stderr,
            ..
        } => {
            for value in [aggregated_output, stdout, stderr].into_iter().flatten() {
                visit(value);
            }
        }
        ThreadItem::FileChange { changes, .. } => {
            for change in changes {
                visit(&mut change.diff);
            }
        }
        ThreadItem::DynamicToolCall {
            content_items: Some(parts),
            ..
        } => {
            for part in parts {
                if let DynamicToolCallOutputContentItem::InputText { text } = part {
                    visit(text);
                }
            }
        }
        ThreadItem::McpToolCall {
            result: Some(result),
            ..
        } => content(&mut result.content, visit),
        _ => {}
    }
}

/// Compact a remote connection's own display notification before staging.
pub fn preview_remote_notification(message: &mut OutgoingMessage) {
    let OutgoingMessage::AppServerNotification(notification) = message else {
        return;
    };
    preview(NOTICE_TEXT_BYTES, |visit| match notification {
        ServerNotification::ItemStarted(notice) => typed_item(&mut notice.item, visit),
        ServerNotification::ItemCompleted(notice) => typed_item(&mut notice.item, visit),
        ServerNotification::TurnDiffUpdated(notice) => visit(&mut notice.diff),
        ServerNotification::FileChangePatchUpdated(notice) => {
            for change in &mut notice.changes {
                visit(&mut change.diff);
            }
        }
        ServerNotification::CommandExecutionOutputDelta(notice) => visit(&mut notice.delta),
        _ => {}
    });
}
