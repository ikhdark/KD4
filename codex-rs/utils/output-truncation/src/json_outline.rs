use std::fmt::Write;

use super::approx_bytes_for_tokens;
use super::approx_token_count_exceeds;
use super::push_omitted_line_range;

/// A line that alone needs more than this share of the budget crowds out every
/// other line, and a byte slice of it is rarely interpretable.
const JSON_LINE_OUTLINE_BUDGET_DIVISOR: usize = 2;
const JSON_OUTLINE_MAX_KEYS: usize = 32;
const JSON_OUTLINE_STRING_CHARS: usize = 48;
const JSON_OUTLINE_MAX_DEPTH: usize = 3;

/// Replaces each oversized single-line JSON value with a one-line structural
/// outline. Line count and order are unchanged, so line coordinates and
/// recovery selectors still refer to the original output; the outlined line
/// reads as omitted, and exact values remain recoverable from the retained
/// output with line or byte selectors. A JSON-looking line does not establish
/// that its containing artifact is a single indexed JSON document.
pub(super) fn outline_oversized_json_lines(
    content: &str,
    max_tokens: usize,
    mut omitted_lines: Option<&mut Vec<(usize, usize)>>,
) -> Option<String> {
    let line_budget = max_tokens / JSON_LINE_OUTLINE_BUDGET_DIVISOR;
    // Outlining is an optional view, not acquisition. Bound the full parse
    // and staging pass relative to the packet; larger captures take the
    // ordinary head/middle/tail path with exact recovery coordinates.
    let work_budget = approx_bytes_for_tokens(max_tokens)
        .saturating_mul(16)
        .clamp(64 * 1024, 1024 * 1024);
    if content.len() > work_budget {
        return None;
    }
    let mut outlined: Option<String> = None;
    let mut offset = 0;
    for (index, line) in content.split_inclusive('\n').enumerate() {
        let body = line.trim_end_matches(['\r', '\n']);
        let trimmed = body.trim();
        let outline = if trimmed.starts_with(['{', '['])
            && approx_token_count_exceeds(body, line_budget)
        {
            json_line_outline(trimmed, body.len(), line_budget)
        } else {
            None
        };
        match outline {
            Some(outline) => {
                if let Some(ranges) = omitted_lines.as_deref_mut() {
                    push_omitted_line_range(ranges, index + 1, index + 1);
                }
                // Plain output needs no replacement buffer. Copy the unchanged
                // prefix only when the first JSON line actually gets outlined.
                let outlined = outlined.get_or_insert_with(|| content[..offset].to_owned());
                outlined.push_str(&outline);
                outlined.push_str(&line[body.len()..]);
            }
            None => {
                if let Some(outlined) = outlined.as_mut() {
                    outlined.push_str(line);
                }
            }
        }
        offset += line.len();
    }
    outlined
}

fn json_line_outline(line: &str, bytes: usize, max_tokens: usize) -> Option<String> {
    let ceiling = approx_bytes_for_tokens(max_tokens).min(bytes.saturating_sub(1));
    let notice = format!(
        "[JSON line of {bytes} bytes outlined; recover exact source with line or byte selectors] "
    );
    let budget = ceiling.checked_sub(notice.len())?;
    // Both container forms need at least the two enclosing delimiters.
    if budget < 2 {
        return None;
    }
    let value = serde_json::from_str::<serde_json::Value>(line).ok()?;
    let mut out = JsonOutlineBuffer { text: String::new(), limit: budget };
    for depth in (0..=JSON_OUTLINE_MAX_DEPTH).rev() {
        out.text.clear();
        if json_outline(&value, depth, &mut out).is_ok() {
            return Some(notice + &out.text);
        }
    }
    None
}

struct JsonOutlineBuffer {
    text: String,
    limit: usize,
}

impl Write for JsonOutlineBuffer {
    fn write_str(&mut self, text: &str) -> std::fmt::Result {
        if text.len() > self.limit - self.text.len() {
            return Err(std::fmt::Error);
        }
        self.text.push_str(text);
        Ok(())
    }
}

fn json_outline(
    value: &serde_json::Value,
    depth: usize,
    out: &mut JsonOutlineBuffer,
) -> std::fmt::Result {
    use serde_json::Value;
    match value {
        Value::Object(map) if depth == 0 => {
            write!(out, "{{…{} keys}}", map.len())?;
        }
        Value::Object(map) => {
            out.write_char('{')?;
            for (index, (key, child)) in map.iter().enumerate() {
                if index == JSON_OUTLINE_MAX_KEYS {
                    write!(out, ",…{} more keys", map.len() - index)?;
                    break;
                }
                if index > 0 {
                    out.write_char(',')?;
                }
                json_outline_string(key, out)?;
                out.write_char(':')?;
                json_outline(child, depth - 1, out)?;
            }
            out.write_char('}')?;
        }
        Value::Array(items) if depth == 0 || items.is_empty() => {
            write!(out, "[…{} items]", items.len())?;
        }
        Value::Array(items) => {
            write!(out, "[{} items; first ", items.len())?;
            json_outline(&items[0], depth - 1, out)?;
            if let Some(last) = items.get(1..).and_then(<[Value]>::last) {
                out.write_str("; last ")?;
                json_outline(last, depth - 1, out)?;
            }
            out.write_char(']')?;
        }
        Value::String(text) => json_outline_string(text, out)?,
        other => {
            write!(out, "{other}")?;
        }
    }
    Ok(())
}

/// Bound the serialized preview of both values and object keys. The outline
/// is lossy; the original string remains in the retained source.
fn json_outline_string(text: &str, out: &mut JsonOutlineBuffer) -> std::fmt::Result {
    let chars = text.chars().count();
    let mut boundary = text.char_indices();
    let prefix = boundary
        .nth(JSON_OUTLINE_STRING_CHARS)
        .map_or(text, |(offset, _)| &text[..offset]);
    write!(out, "{}", serde_json::Value::String(prefix.to_owned()))?;
    if chars > JSON_OUTLINE_STRING_CHARS {
        write!(out, "…({chars} chars)")?;
    }
    Ok(())
}
