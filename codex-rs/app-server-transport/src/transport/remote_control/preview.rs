//! Display-only Remote previews. Never mutate the stored or Desktop history.

use crate::outgoing_message::OutgoingMessage;
use codex_app_server_protocol_types::DynamicToolCallOutputContentItem;
use codex_app_server_protocol_types::PatchChangeKind;
use codex_app_server_protocol_types::ServerNotification;
use codex_app_server_protocol_types::ThreadItem;
use serde_json::Value;

const NO_NEWLINE_MARKER: &str = "\\ No newline at end of file";

pub const REMOTE_PREVIEW_FIELD_BYTES: usize = 8 * 1024;
const RESPONSE_TEXT_BYTES: usize = 4 * 1024 * 1024;
const NOTICE_TEXT_BYTES: usize = 64 * 1024;
const FIELD_MARKER_PREFIX: &str = "\n[Phone preview: ";
const FIELD_MARKER_SUFFIX: &str =
    " bytes omitted; full output remains in Desktop and saved history.]";
const AGGREGATE_MARKER: &str =
    "\n[Phone preview: additional text omitted; full output remains in Desktop and saved history.]";

#[derive(Clone, Copy, PartialEq, Eq)]
enum TextKind {
    Plain,
    UnifiedDiff,
}

type TextVisitor<'a> = dyn FnMut(&mut String, TextKind) + 'a;

fn utf8_prefix(value: &str, mut end: usize) -> usize {
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    end
}

// Oversized diff previews stop at a complete hunk, including a no-newline
// marker if present. Omission prose is not unified diff syntax.
fn complete_diff_prefix(value: &str, limit: usize) -> usize {
    fn count(range: &str, sign: char) -> Option<usize> {
        let range = range.strip_prefix(sign)?;
        let (start, lines) = range.split_once(',').unwrap_or((range, "1"));
        let _: usize = start.parse().ok()?;
        lines.parse().ok()
    }

    let mut offset = 0;
    let mut safe_end = 0;
    let mut hunk: Option<(usize, usize)> = None;
    for line in value[..utf8_prefix(value, limit)].split_inclusive('\n') {
        if !line.ends_with('\n') {
            break;
        }
        offset += line.len();
        if let Some((old, new)) = &mut hunk {
            match line.as_bytes().first() {
                Some(b' ') if *old > 0 && *new > 0 => { *old -= 1; *new -= 1; }
                Some(b'-') if *old > 0 => *old -= 1,
                Some(b'+') if *new > 0 => *new -= 1,
                Some(b'\\') if line.starts_with(NO_NEWLINE_MARKER) => {}
                _ => break,
            }
            if *old == 0 && *new == 0 {
                // Do not cut just before a marker and change its line ending.
                let rest = &value[offset..];
                let end = if rest.starts_with(NO_NEWLINE_MARKER) {
                    rest.find('\n').map_or(value.len(), |newline| offset + newline + 1)
                } else {
                    offset
                };
                if end > limit {
                    break;
                }
                safe_end = end;
                hunk = None;
            }
        } else if line.starts_with("@@ ") {
            let mut parts = line.split_ascii_whitespace().skip(1);
            hunk = (|| Some((count(parts.next()?, '-')?, count(parts.next()?, '+')?)))();
            if hunk.is_none() || parts.next() != Some("@@") {
                break;
            }
        }
    }
    safe_end
}

/// Return the retained source bytes and total preview bytes, including any marker.
fn field_size(value: &str, remaining: usize, kind: TextKind) -> (usize, usize) {
    let limit = REMOTE_PREVIEW_FIELD_BYTES.min(remaining);
    if value.len() <= limit {
        return (value.len(), value.len());
    }
    if kind == TextKind::UnifiedDiff {
        let end = complete_diff_prefix(value, limit);
        return (end, end);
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
    visit(&mut |value, kind| {
        if let Some(remaining) = available {
            let (end, bytes) = field_size(value, remaining, kind);
            needs_preview |= end < value.len();
            available = remaining.checked_sub(bytes);
        }
    });
    if !needs_preview {
        return;
    }

    let mut marker = available.is_none().then_some(AGGREGATE_MARKER);
    let mut remaining = limit - marker.map_or(0, str::len);
    visit(&mut |value, kind| {
        let (end, bytes) = field_size(value, remaining, kind);
        if bytes <= remaining {
            remaining -= bytes;
            let omitted = value.len() - end;
            if omitted != 0 {
                value.truncate(end);
                if kind == TextKind::Plain {
                    value.push_str(&format!(
                        "{FIELD_MARKER_PREFIX}{omitted}{FIELD_MARKER_SUFFIX}"
                    ));
                }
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
        visit(value, TextKind::Plain);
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
                    let kind = if change.pointer("/kind/type").and_then(Value::as_str) == Some("update")
                        && change.pointer("/kind/movePath").is_none_or(Value::is_null)
                    {
                        TextKind::UnifiedDiff
                    } else {
                        TextKind::Plain
                    };
                    if let Some(Value::String(diff)) = change.get_mut("diff") {
                        visit(diff, kind);
                    }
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
                visit(value, TextKind::Plain);
            }
        }
        ThreadItem::FileChange { changes, .. } => {
            for change in changes {
                let kind = typed_diff_kind(&change.kind);
                visit(&mut change.diff, kind);
            }
        }
        ThreadItem::DynamicToolCall {
            content_items: Some(parts),
            ..
        } => {
            for part in parts {
                if let DynamicToolCallOutputContentItem::InputText { text } = part {
                    visit(text, TextKind::Plain);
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

fn typed_diff_kind(kind: &PatchChangeKind) -> TextKind {
    match kind {
        PatchChangeKind::Update { move_path: None, .. } => TextKind::UnifiedDiff,
        // Add/delete contain plain file content, and moves include prose from
        // the item builder. Preserve their existing text preview contract.
        _ => TextKind::Plain,
    }
}

/// Compact a remote connection's own display notification before staging.
pub fn preview_remote_notification(message: &mut OutgoingMessage) {
    let OutgoingMessage::AppServerNotification(notification) = message else {
        return;
    };
    // The optional diagnostic profile can dwarf the entire live conversation.
    // Keep it intact on full reads and Desktop, never send a partial profile.
    if let ServerNotification::TurnCompleted(notice) = notification
        && let Some(timing) = notice.timing.as_ref()
        && crate::transport::serialized_request_bytes_up_to(timing, NOTICE_TEXT_BYTES)
            > NOTICE_TEXT_BYTES
    {
        notice.timing = None;
    }
    if let ServerNotification::ThreadSettingsUpdated(notice) = notification {
        use codex_app_server_protocol_types::LegacyCollaborationMode;
        use codex_app_server_protocol_types::LegacyCollaborationSettings;
        use codex_app_server_protocol_types::LegacySandboxPolicy;
        use codex_app_server_protocol_types::ModeKind;

        let settings = &mut notice.thread_settings;
        settings.sandbox_policy = Some(LegacySandboxPolicy::for_remote(
            &settings.permission_profile,
            &settings.cwd,
        ));
        settings.collaboration_mode = Some(LegacyCollaborationMode {
            mode: ModeKind::Default,
            settings: LegacyCollaborationSettings {
                model: settings.model.clone(),
                reasoning_effort: settings.effort.clone(),
                developer_instructions: None,
            },
        });
    }
    preview(NOTICE_TEXT_BYTES, |visit| match notification {
        ServerNotification::ItemStarted(notice) => typed_item(&mut notice.item, visit),
        ServerNotification::ItemCompleted(notice) => typed_item(&mut notice.item, visit),
        ServerNotification::TurnDiffUpdated(notice) => visit(&mut notice.diff, TextKind::UnifiedDiff),
        ServerNotification::FileChangePatchUpdated(notice) => {
            for change in &mut notice.changes {
                let kind = typed_diff_kind(&change.kind);
                visit(&mut change.diff, kind);
            }
        }
        ServerNotification::CommandExecutionOutputDelta(notice) => visit(&mut notice.delta, TextKind::Plain),
        _ => {}
    });
}
