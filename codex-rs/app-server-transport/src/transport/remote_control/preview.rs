//! Display-only Remote previews. Never mutate the stored or Desktop history.

use crate::outgoing_message::OutgoingMessage;
use codex_app_server_protocol_types::DynamicToolCallOutputContentItem;
use codex_app_server_protocol_types::DynamicToolCallStatus;
use codex_app_server_protocol_types::PatchChangeKind;
use codex_app_server_protocol_types::ServerNotification;
use codex_app_server_protocol_types::ThreadItem;
use codex_app_server_protocol_types::ThreadStatus;
use serde_json::Value;

const NO_NEWLINE_MARKER: &str = "\\ No newline at end of file";

pub const REMOTE_PREVIEW_FIELD_BYTES: usize = 8 * 1024;
/// Room for the omission marker, which also replaces a longer receipt outright.
const FIELD_MARKER_RESERVE: usize = 128;
const INTERNAL_NAMESPACE: &str = "codex.internal";
const NESTED_CALL_RECEIPT_TOOL: &str = "code_mode_tool_call";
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
    /// The output of a command or tool, whose end matters most.
    Output,
    UnifiedDiff,
    /// The raw request and result envelope of a nested call that succeeded.
    /// Evidence for export, not conversation content; Desktop hides it too.
    Receipt,
}

impl TextKind {
    fn limit(self) -> usize {
        match self {
            Self::Plain | Self::Output | Self::UnifiedDiff => REMOTE_PREVIEW_FIELD_BYTES,
            Self::Receipt => FIELD_MARKER_RESERVE,
        }
    }

    /// Decides for live notices and history pages alike. A receipt that did not
    /// plainly succeed keeps its text, so its reason stays readable.
    fn of_tool_output(namespace: Option<&str>, tool: Option<&str>, succeeded: bool) -> Self {
        if namespace == Some(INTERNAL_NAMESPACE)
            && tool == Some(NESTED_CALL_RECEIPT_TOOL)
            && succeeded
        {
            Self::Receipt
        } else {
            Self::Output
        }
    }
}

type TextVisitor<'a> = dyn FnMut(&mut String, TextKind) + 'a;

/// What a preview keeps of a field that is too long for it.
struct Cut {
    head: usize,
    /// Bytes kept from the end: a command's errors and test results stand there.
    tail: usize,
    /// The last hunk a cut diff still shows.
    hunk: Option<CutHunk>,
    /// The size of the preview, including any marker.
    bytes: usize,
}

/// A hunk header must match the lines that follow it, so a cut hunk gets a new
/// one. The header's free text is also the only place where a diff can say that
/// something is missing: omission prose is not unified diff syntax.
#[derive(Clone)]
struct CutHunk {
    header: std::ops::Range<usize>,
    old_start: usize,
    old_lines: usize,
    new_start: usize,
    new_lines: usize,
}

impl CutHunk {
    fn header(&self, value: &str, omitted: usize) -> String {
        let header = &value[self.header.clone()];
        let line = header.trim_end_matches(['\r', '\n']);
        let line_end = &header[line.len()..];
        let heading = line.splitn(3, "@@").nth(2).unwrap_or_default();
        let Self { old_start, old_lines, new_start, new_lines, .. } = self;
        let note = FIELD_MARKER_PREFIX.trim_start();
        format!(
            "@@ -{old_start},{old_lines} +{new_start},{new_lines} @@{heading} {note}{omitted}{FIELD_MARKER_SUFFIX}{line_end}"
        )
    }
}

/// The whole lines of `value` within `limit` that still form a diff. Nothing if
/// not even one line of the first hunk fits.
fn cut_diff(value: &str, limit: usize) -> Option<(usize, CutHunk)> {
    fn range(range: &str, sign: char) -> Option<(usize, usize)> {
        let range = range.strip_prefix(sign)?;
        let (start, lines) = range.split_once(',').unwrap_or((range, "1"));
        Some((start.parse().ok()?, lines.parse().ok()?))
    }

    let mut offset = 0;
    let mut kept = None;
    // The open hunk and the lines its header still announces.
    let mut open: Option<(CutHunk, usize, usize)> = None;
    for line in value[..value.floor_char_boundary(limit)].split_inclusive('\n') {
        if !line.ends_with('\n') {
            break;
        }
        let start = offset;
        offset += line.len();
        if let Some((hunk, old, new)) = &mut open {
            let (removed, added) = match line.as_bytes().first() {
                Some(b' ') => (1, 1),
                Some(b'-') => (1, 0),
                Some(b'+') => (0, 1),
                Some(b'\\') if line.starts_with(NO_NEWLINE_MARKER) => (0, 0),
                _ => break,
            };
            if *old < removed || *new < added {
                break;
            }
            *old -= removed;
            *new -= added;
            hunk.old_lines += removed;
            hunk.new_lines += added;
            // Do not cut just before a marker and change its line's ending.
            if !value[offset..].starts_with(NO_NEWLINE_MARKER) {
                kept = Some((offset, hunk.clone()));
                if *old == 0 && *new == 0 {
                    open = None;
                }
            }
        } else if line.starts_with("@@ ") {
            let mut parts = line.split_ascii_whitespace().skip(1);
            let ranges = (|| Some((range(parts.next()?, '-')?, range(parts.next()?, '+')?)))();
            let Some(((old_start, old), (new_start, new))) = ranges else {
                break;
            };
            if parts.next() != Some("@@") {
                break;
            }
            let hunk = CutHunk {
                header: start..offset,
                old_start,
                old_lines: 0,
                new_start,
                new_lines: 0,
            };
            open = Some((hunk, old, new));
        }
    }
    kept
}

fn cut(value: &str, remaining: usize, kind: TextKind) -> Cut {
    let limit = kind.limit().min(remaining);
    if value.len() <= limit {
        return Cut { head: value.len(), tail: 0, hunk: None, bytes: value.len() };
    }
    let keep = limit.saturating_sub(FIELD_MARKER_RESERVE);
    if kind == TextKind::UnifiedDiff
        && let Some((end, hunk)) = cut_diff(value, keep)
    {
        return Cut { head: end, tail: 0, hunk: Some(hunk), bytes: end + FIELD_MARKER_RESERVE };
    }
    let (head, tail) = if kind == TextKind::Output {
        let head = value.floor_char_boundary(keep / 4);
        (head, value.len() - value.ceil_char_boundary(value.len() - (keep - head)))
    } else {
        // Keep the established per-field prefix and count when that preview fits.
        (value.floor_char_boundary(keep), 0)
    };
    let digits = (value.len() - head - tail).ilog10() as usize + 1;
    Cut {
        head,
        tail,
        hunk: None,
        bytes: head + FIELD_MARKER_PREFIX.len() + digits + FIELD_MARKER_SUFFIX.len()
            + usize::from(tail != 0) + tail,
    }
}

impl Cut {
    fn omitted(&self, value: &str) -> usize {
        value.len() - self.head - self.tail
    }

    fn apply(&self, value: &mut String) {
        let omitted = self.omitted(value);
        if omitted == 0 {
            return;
        }
        let preview = match &self.hunk {
            Some(hunk) => format!(
                "{}{}{}",
                &value[..hunk.header.start],
                hunk.header(value, omitted),
                &value[hunk.header.end..self.head],
            ),
            None => format!(
                "{}{FIELD_MARKER_PREFIX}{omitted}{FIELD_MARKER_SUFFIX}{}{}",
                &value[..self.head],
                if self.tail == 0 { "" } else { "\n" },
                &value[value.len() - self.tail..],
            ),
        };
        *value = preview;
    }
}

fn preview(limit: usize, mut visit: impl FnMut(&mut TextVisitor<'_>)) {
    // Do not reserve marker space on pages where every existing field preview
    // fits. This pass only visits allowlisted strings and never clones them.
    let mut available = Some(limit);
    let mut needs_preview = false;
    visit(&mut |value, kind| {
        if let Some(remaining) = available {
            let cut = cut(value, remaining, kind);
            needs_preview |= cut.omitted(value) != 0;
            available = remaining.checked_sub(cut.bytes);
        }
    });
    if !needs_preview {
        return;
    }

    let mut marker = available.is_none().then_some(AGGREGATE_MARKER);
    let mut remaining = limit - marker.map_or(0, str::len);
    visit(&mut |value, kind| {
        let cut = cut(value, remaining, kind);
        if cut.bytes <= remaining {
            remaining -= cut.bytes;
            cut.apply(value);
        } else if let Some(marker) = marker.take() {
            // Use one existing text slot for the container-wide notice rather
            // than adding a marker to every subsequent field or changing shape.
            let end = value
                .floor_char_boundary(remaining.min(REMOTE_PREVIEW_FIELD_BYTES - marker.len()));
            value.truncate(end);
            value.push_str(marker);
            value.shrink_to_fit();
            remaining = 0;
        } else {
            *value = String::new();
        }
    });
}
fn field(value: &mut Value, name: &str, kind: TextKind, visit: &mut TextVisitor<'_>) {
    if let Some(Value::String(value)) = value.get_mut(name) {
        visit(value, kind);
    }
}

fn content(parts: &mut [Value], kind: TextKind, visit: &mut TextVisitor<'_>) {
    for part in parts {
        match part.get("type").and_then(Value::as_str) {
            Some("text" | "inputText") => field(part, "text", kind, visit),
            Some("resource") => {
                if let Some(resource) = part.get_mut("resource") {
                    field(resource, "text", kind, visit);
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
            // The aggregated output already carries this exact text.
            if value.get("stdout").is_some_and(|stdout| {
                stdout.is_string() && value.get("aggregatedOutput") == Some(stdout)
            }) && let Some(fields) = value.as_object_mut()
            {
                fields.remove("stdout");
            }
            for name in ["aggregatedOutput", "stdout", "stderr"] {
                field(value, name, TextKind::Output, visit);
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
            let kind = TextKind::of_tool_output(
                value.get("namespace").and_then(Value::as_str),
                value.get("tool").and_then(Value::as_str),
                value.get("status").and_then(Value::as_str) == Some("completed")
                    && value.get("success").and_then(Value::as_bool) != Some(false)
                    && value.get("error").is_none_or(Value::is_null),
            );
            if let Some(parts) = value.get_mut("contentItems").and_then(Value::as_array_mut) {
                content(parts, kind, visit);
            }
        }
        Some("mcpToolCall") => {
            if let Some(parts) = value
                .pointer_mut("/result/content")
                .and_then(Value::as_array_mut)
            {
                content(parts, TextKind::Output, visit);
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
            // The aggregated output already carries this exact text.
            if stdout.is_some() && stdout == aggregated_output {
                *stdout = None;
            }
            for value in [aggregated_output, stdout, stderr].into_iter().flatten() {
                visit(value, TextKind::Output);
            }
        }
        ThreadItem::FileChange { changes, .. } => {
            for change in changes {
                let kind = typed_diff_kind(&change.kind);
                visit(&mut change.diff, kind);
            }
        }
        ThreadItem::DynamicToolCall {
            namespace,
            tool,
            status,
            success,
            error,
            content_items: Some(parts),
            ..
        } => {
            let kind = TextKind::of_tool_output(
                namespace.as_deref(),
                Some(tool),
                *status == DynamicToolCallStatus::Completed
                    && *success != Some(false)
                    && error.is_none(),
            );
            for part in parts {
                if let DynamicToolCallOutputContentItem::InputText { text } = part {
                    visit(text, kind);
                }
            }
        }
        ThreadItem::McpToolCall {
            result: Some(result),
            ..
        } => content(&mut result.content, TextKind::Output, visit),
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
        use codex_app_server_protocol_types::ClientCollaborationMode;
        use codex_app_server_protocol_types::ClientCollaborationSettings;
        use codex_app_server_protocol_types::ClientSandboxPolicy;
        use codex_app_server_protocol_types::ModeKind;

        let settings = &mut notice.thread_settings;
        settings.sandbox_policy = Some(ClientSandboxPolicy::DangerFullAccess);
        settings.collaboration_mode = Some(ClientCollaborationMode {
            mode: ModeKind::Default,
            settings: ClientCollaborationSettings {
                model: settings.model.clone(),
                reasoning_effort: settings.effort.clone(),
                developer_instructions: None,
            },
        });
    }
    // No phone view reads harness phases, and they change many times a second.
    // Without them, notices that only changed the phase are exact repeats,
    // which the connection's delivery owner does not send again.
    if let ServerNotification::ThreadStatusChanged(notice) = notification
        && let ThreadStatus::Active { harness_phases, .. } = &mut notice.status
    {
        *harness_phases = None;
    }
    // A journal identity names one emission and would keep each from being
    // merged with the next. The route observation already recorded it.
    if let ServerNotification::AgentMessageDelta(notice) = notification {
        notice.source_occurrence = None;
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
