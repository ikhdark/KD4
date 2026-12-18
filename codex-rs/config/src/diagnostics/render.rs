use super::ConfigError;
use std::fmt::Write;
use unicode_width::UnicodeWidthStr;

const MAX_ERROR_MESSAGE_CHARS: usize = 512;
const MAX_EXCERPT_CHARS: usize = 160;
const EXCERPT_CONTEXT_BEFORE: usize = 40;
const MAX_HIGHLIGHT_CHARS: usize = 80;

pub(super) fn bounded_error_message(message: &str) -> (&str, &str, &str) {
    // Keep the end: deserializers often put the expected type after the value.
    const TAIL_CHARS: usize = 128;
    if let Some((head, _)) = message
        .char_indices()
        .nth(MAX_ERROR_MESSAGE_CHARS - TAIL_CHARS)
        && let Some((tail, _)) = message.char_indices().rev().nth(TAIL_CHARS - 1)
        && head < tail
    {
        (&message[..head], "…", &message[tail..])
    } else {
        (message, "", "")
    }
}

pub fn format_config_error(error: &ConfigError, contents: &str) -> String {
    let mut output = String::new();
    let start = error.range.start;
    let (message, ellipsis, message_end) = bounded_error_message(&error.message);
    let _ = writeln!(
        output,
        "{}:{}:{}: {message}{ellipsis}{message_end}",
        error.path.display(),
        start.line,
        start.column
    );

    let line_index = start.line.saturating_sub(1);
    let line = match contents.lines().nth(line_index) {
        Some(line) => line.trim_end_matches('\r'),
        None => return output.trim_end().to_string(),
    };

    let line_number = start.line;
    let gutter = line_number.checked_ilog10().unwrap_or(0) as usize + 1;
    let line_chars = line.chars().count();
    let anchor = start.column.saturating_sub(1).min(line_chars);
    let excerpt_start = anchor
        .saturating_sub(EXCERPT_CONTEXT_BEFORE)
        .min(line_chars.saturating_sub(MAX_EXCERPT_CHARS));
    let excerpt_end = (excerpt_start + MAX_EXCERPT_CHARS).min(line_chars);
    let mut boundaries = line.char_indices().map(|(offset, _)| offset);
    let start_byte = boundaries.nth(excerpt_start).unwrap_or(line.len());
    let end_byte = excerpt_end
        .checked_sub(excerpt_start + 1)
        .and_then(|offset| boundaries.nth(offset))
        .unwrap_or(line.len());
    let excerpt = &line[start_byte..end_byte];
    let leading = if excerpt_start > 0 { "…" } else { "" };
    let trailing = if excerpt_end < line_chars { "…" } else { "" };

    let _ = writeln!(output, "{:width$} |", "", width = gutter);
    let _ = writeln!(
        output,
        "{line_number:>gutter$} | {leading}{excerpt}{trailing}"
    );

    let highlight_len =
        if error.range.end.line == start.line && error.range.end.column >= start.column {
            (error.range.end.column - start.column).saturating_add(1)
        } else {
            1
        };
    let highlight_len = highlight_len
        .min(MAX_HIGHLIGHT_CHARS)
        .min(excerpt_end.saturating_sub(anchor).max(1));
    let anchor_chars = anchor - excerpt_start;
    let anchor_byte = excerpt
        .char_indices()
        .nth(anchor_chars)
        .map_or(excerpt.len(), |(offset, _)| offset);
    let highlight_end_byte = excerpt
        .char_indices()
        .nth(anchor_chars + highlight_len)
        .map_or(excerpt.len(), |(offset, _)| offset);
    let gutter_end = gutter + " | ".len();
    let excerpt_column = gutter_end + leading.width();
    let caret_column = terminal_column_after(excerpt_column, &excerpt[..anchor_byte]);
    let end_column = terminal_column_after(excerpt_column, &excerpt[..highlight_end_byte]);
    let spaces = " ".repeat(caret_column - gutter_end);
    let carets = "^".repeat(end_column.saturating_sub(caret_column).max(1));
    let _ = writeln!(output, "{:gutter$} | {spaces}{carets}", "");
    output.trim_end().to_string()
}

fn terminal_column_after(start: usize, text: &str) -> usize {
    const TAB_STOP: usize = 8;
    let mut column = start;
    for (index, segment) in text.split('\t').enumerate() {
        if index > 0 {
            column += TAB_STOP - column % TAB_STOP;
        }
        column += segment.width();
    }
    column
}

pub async fn format_config_error_with_source(error: &ConfigError) -> String {
    format_config_error(error, error.source.as_deref().unwrap_or(""))
}
