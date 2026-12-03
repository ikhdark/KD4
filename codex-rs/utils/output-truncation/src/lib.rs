//! Helpers for truncating tool and exec output using [`TruncationPolicy`](codex_protocol::protocol::TruncationPolicy).

use codex_protocol::models::FunctionCallOutputContentItem;
pub use codex_utils_string::approx_bytes_for_tokens;
pub use codex_utils_string::approx_token_count;
pub use codex_utils_string::approx_token_count_exceeds;
pub use codex_utils_string::approx_tokens_from_byte_count;
use std::borrow::Cow;
use std::fmt::Write;

mod tokenizer;
pub use tokenizer::OutputAttribution;
pub use tokenizer::SearchRecord;
pub use tokenizer::SourceFrame;
pub use tokenizer::model_token_count;
pub use tokenizer::model_token_count_capped;
pub use tokenizer::truncate_model_text;
pub use tokenizer::truncate_model_text_at_lines;
pub use tokenizer::truncate_model_text_at_lines_with_artifact;
pub use tokenizer::truncate_model_text_at_lines_with_limits;
pub use tokenizer::truncate_model_text_at_lines_with_recovery;
pub use tokenizer::truncate_model_text_with_attribution;
pub use tokenizer::warm_model_tokenizer;

pub use codex_protocol::protocol::TruncationPolicy;

/// Conservative coherent-packet model-projection defaults. Formation happens before token
/// minimization, and explicit requests remain bounded by the caller-supplied
/// model hard limit.
///
/// Successful output carries the evidence a turn is built on. Repository
/// discovery routinely produces several hundred lines of it, so the success
/// budget matches the failure budget rather than sitting below it; a stack
/// trace is not worth more room than the search results that answer the task.
pub const DEFAULT_SUCCESS_OUTPUT_TOKENS: usize = 10_000;
pub const DEFAULT_FAILURE_OUTPUT_TOKENS: usize = 10_000;
/// Nested consumers apply their own ceiling independently.
pub const DEFAULT_DIAGNOSTIC_OUTPUT_TOKENS: usize = 10_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputOutcome {
    Success,
    Failure,
    TimedOut,
    Skipped,
}

/// Classification supplied by the producing tool before model projection.
///
/// A shared projector can choose a ceiling without inspecting rendered output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputDiagnosticClass {
    Normal,
    HighSignal,
}

impl OutputOutcome {
    pub fn from_exit_status(exit_code: Option<i32>, timed_out: bool) -> Self {
        if timed_out {
            Self::TimedOut
        } else if exit_code == Some(0) {
            Self::Success
        } else {
            Self::Failure
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OutputLimitResolution {
    pub requested_limit: Option<usize>,
    pub default_limit: usize,
    pub hard_limit: usize,
    pub applied_limit: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TruncatedTextOutput {
    pub text: String,
    pub was_truncated: bool,
}

pub fn adaptive_output_budget_description() -> String {
    // Naming three identical ceilings tells the model nothing.
    if DEFAULT_FAILURE_OUTPUT_TOKENS == DEFAULT_SUCCESS_OUTPUT_TOKENS
        && DEFAULT_DIAGNOSTIC_OUTPUT_TOKENS == DEFAULT_SUCCESS_OUTPUT_TOKENS
    {
        return format!("Defaults to up to {DEFAULT_SUCCESS_OUTPUT_TOKENS} tokens");
    }
    format!(
        "Defaults to a coherent packet of up to {DEFAULT_SUCCESS_OUTPUT_TOKENS} tokens; \
         failure/timeout and high-signal diagnostics use up to \
         {DEFAULT_FAILURE_OUTPUT_TOKENS} and {DEFAULT_DIAGNOSTIC_OUTPUT_TOKENS} tokens respectively"
    )
}

pub fn resolve_output_limits(
    requested_limit: Option<usize>,
    outcome: OutputOutcome,
    command_text: Option<&str>,
    output_text: &str,
    hard_limit: usize,
) -> OutputLimitResolution {
    let normal = resolve_projected_output_limits(
        requested_limit,
        outcome,
        OutputDiagnosticClass::Normal,
        hard_limit,
    );
    // Classification remains available to producers that actually consume it.
    // Here it matters only if it can change the reported default/ceiling.
    if normal.default_limit == DEFAULT_DIAGNOSTIC_OUTPUT_TOKENS {
        normal
    } else {
        resolve_projected_output_limits(
            requested_limit, outcome, classify_diagnostic(command_text, output_text), hard_limit,
        )
    }
}

/// Resolves a model-visible projection using producer-supplied metadata.
///
/// This intentionally does not inspect output text. Text classification, if a
/// producer needs it, belongs at the producer boundary before rendering.
pub fn resolve_projected_output_limits(
    requested_limit: Option<usize>,
    outcome: OutputOutcome,
    diagnostic_class: OutputDiagnosticClass,
    hard_limit: usize,
) -> OutputLimitResolution {
    let default_limit = match diagnostic_class {
        OutputDiagnosticClass::HighSignal => DEFAULT_DIAGNOSTIC_OUTPUT_TOKENS,
        OutputDiagnosticClass::Normal => match outcome {
            OutputOutcome::Success | OutputOutcome::Skipped => DEFAULT_SUCCESS_OUTPUT_TOKENS,
            OutputOutcome::Failure | OutputOutcome::TimedOut => DEFAULT_FAILURE_OUTPUT_TOKENS,
        },
    };

    OutputLimitResolution {
        requested_limit,
        default_limit,
        hard_limit,
        applied_limit: requested_limit.unwrap_or(default_limit).min(hard_limit),
    }
}

/// Classifies raw producer output for tools that do not have a stronger native
/// diagnostic signal. Model projection consumes the resulting enum rather than
/// parsing a rendered response.
pub fn classify_diagnostic(command_text: Option<&str>, output_text: &str) -> OutputDiagnosticClass {
    if is_high_signal_diagnostic(command_text, output_text) {
        OutputDiagnosticClass::HighSignal
    } else {
        OutputDiagnosticClass::Normal
    }
}

pub fn truncate_text_with_output_limit(
    content: &str,
    limits: OutputLimitResolution,
) -> TruncatedTextOutput {
    let text = truncate_text_to_token_ceiling_cow(content, limits.applied_limit);
    let was_truncated = matches!(text, Cow::Owned(_));
    TruncatedTextOutput {
        text: text.into_owned(),
        was_truncated,
    }
}

/// Truncates text while ensuring the returned value itself does not exceed the
/// requested approximate-token ceiling, including any truncation marker.
pub fn truncate_text_to_token_ceiling(content: &str, max_tokens: usize) -> String {
    truncate_text_to_token_ceiling_cow(content, max_tokens).into_owned()
}

fn truncate_text_to_token_ceiling_cow(content: &str, max_tokens: usize) -> Cow<'_, str> {
    if !approx_token_count_exceeds(content, max_tokens) {
        return Cow::Borrowed(content);
    }
    if max_tokens == 0 {
        return Cow::Owned(String::new());
    }
    Cow::Owned(truncate_over_budget_text(content, max_tokens))
}

fn truncate_over_budget_text(content: &str, max_tokens: usize) -> String {
    truncate_over_budget_text_with_markers(content, max_tokens, false, false, None).0
}

/// Projection-boundary truncation. Line coordinates refer to the original text,
/// including CRLF input; a seam within a long line is explicitly labelled partial.
pub fn truncate_text_with_line_markers(content: &str, max_tokens: usize) -> String {
    if !approx_token_count_exceeds(content, max_tokens) {
        return content.to_string();
    }
    truncate_over_budget_text_with_markers(content, max_tokens, true, false, None).0
}


/// Prefix newline counts at the beginning, midpoint, and end. The retained
/// regions shrink toward those anchors, so fitting scans only nearby bytes.
#[derive(Clone, Copy)]
struct NewlineAnchors {
    middle: usize,
    middle_count: usize,
    total_count: usize,
}

impl NewlineAnchors {
    fn new(content: &str) -> Self {
        let middle = content.len() / 2;
        let (before, after) = content.as_bytes().split_at(middle);
        let middle_count = count_newlines(before);
        Self {
            middle,
            middle_count,
            total_count: middle_count + count_newlines(after),
        }
    }

    fn line_count(self, content: &str) -> usize {
        self.total_count + usize::from(!content.is_empty() && !content.ends_with('\n'))
    }

    fn count_before(self, content: &str, seam: usize) -> usize {
        let bytes = content.as_bytes();
        let anchors = [(0, 0), (self.middle, self.middle_count), (bytes.len(), self.total_count)];
        let (anchor, count) = anchors
            .into_iter()
            .min_by_key(|(anchor, _)| seam.abs_diff(*anchor))
            .unwrap();
        if seam >= anchor {
            count + count_newlines(&bytes[anchor..seam])
        } else {
            count - count_newlines(&bytes[seam..anchor])
        }
    }

    fn omission(self, content: &str, (start, end): (usize, usize)) -> OmittedLineSpan {
        let bytes = content.as_bytes();
        let follows_newline = |seam: usize| seam > 0 && bytes[seam - 1] == b'\n';
        OmittedLineSpan {
            first: self.count_before(content, start) + 1,
            last: self.count_before(content, end) + 1 - usize::from(follows_newline(end)),
            partial: (start > 0 && !follows_newline(start))
                || (end < bytes.len() && end > 0 && !follows_newline(end)),
        }
    }
}

fn count_newlines(bytes: &[u8]) -> usize {
    bytes.iter().filter(|&&byte| byte == b'\n').count()
}

/// 1-based inclusive lines touched by an omitted byte range.
struct OmittedLineSpan {
    first: usize,
    last: usize,
    partial: bool,
}

impl OmittedLineSpan {
    fn marker(&self, total: usize) -> String {
        let Self { first, last, partial } = self;
        format!(
            "\n[omitted lines {first}-{last} of {total}{}]\n",
            if *partial { "; boundary lines partially retained" } else { "" },
        )
    }
}

const OMITTED_RANGE_MAX_LINES: usize = 200;

/// First bounded run of undisplayed source lines from a summary producer's
/// ordered, one-based source line numbers. Rendered text is not a line map:
/// literal command output can look exactly like a numbered summary row.
pub fn first_omitted_line_range(
    line_count: usize,
    displayed_lines: impl IntoIterator<Item = usize>,
) -> Option<(usize, usize)> {
    let bounded = |first: usize, last: usize| {
        (first, last.min(first.saturating_add(OMITTED_RANGE_MAX_LINES - 1)))
    };
    let mut first = 1;
    for line in displayed_lines {
        if line > line_count {
            break;
        }
        if line > first {
            return Some(bounded(first, line - 1));
        }
        if line == first {
            if line == line_count {
                return None;
            }
            first += 1;
        }
    }
    (first <= line_count).then(|| bounded(first, line_count))
}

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
fn outline_oversized_json_lines(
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

/// Ordered, non-overlapping byte spans copied verbatim from the truncator input.
/// Empty spans pad the fixed-size array (at most head, middle, and tail).
pub type DisplayedSourceSpans = [(usize, usize); 3];

#[derive(Default)]
struct OmissionCoordinates {
    lines: Vec<(usize, usize)>,
    has_line_markers: bool,
}

fn push_omitted_line_range(ranges: &mut Vec<(usize, usize)>, first: usize, last: usize) {
    if let Some(previous) = ranges.last_mut()
        && first <= previous.1.saturating_add(1)
    {
        previous.1 = previous.1.max(last);
    } else {
        ranges.push((first, last));
    }
}

fn recover_omitted_lines(
    gaps: [(usize, usize); 2],
    spans: [OmittedLineSpan; 2],
) -> Vec<(usize, usize)> {
    let mut ranges = Vec::new();
    for ((start, end), span) in gaps.into_iter().zip(spans) {
        if start < end {
            push_omitted_line_range(&mut ranges, span.first, span.last);
        }
    }
    ranges
}

/// When requested, return the source lines touched by any cut or JSON outline.
/// Outlining retains line coordinates but invalidates verbatim byte mapping.
fn truncate_over_budget_text_with_markers(
    content: &str,
    max_tokens: usize,
    line_markers: bool,
    recovery_coordinates: bool,
    source_lines: Option<NewlineAnchors>,
) -> (String, OmissionCoordinates, Option<DisplayedSourceSpans>) {
    if max_tokens == 0 {
        let spans = [(0, 0); 3];
        let omitted = if recovery_coordinates && !content.is_empty() {
            vec![(1, content.lines().count())]
        } else {
            Vec::new()
        };
        return (
            String::new(),
            OmissionCoordinates { lines: omitted, has_line_markers: false },
            Some(spans),
        );
    }
    let mut outlined_lines = Vec::new();
    if let Some(outlined) = outline_oversized_json_lines(
        content,
        max_tokens,
        recovery_coordinates.then_some(&mut outlined_lines),
    ) {
        if !approx_token_count_exceeds(&outlined, max_tokens) {
            return (
                outlined,
                OmissionCoordinates { lines: outlined_lines, has_line_markers: false },
                None,
            );
        }
        let (text, mut coordinates, _) = truncate_over_budget_lines_with_markers(
            &outlined,
            max_tokens,
            line_markers,
            recovery_coordinates,
            None,
        );
        if coordinates.lines.is_empty() {
            coordinates.lines = outlined_lines;
        } else {
            outlined_lines.append(&mut coordinates.lines);
            outlined_lines.sort_unstable();
            for (first, last) in outlined_lines {
                push_omitted_line_range(&mut coordinates.lines, first, last);
            }
        }
        return (text, coordinates, None);
    }
    truncate_over_budget_lines_with_markers(
        content, max_tokens, line_markers, recovery_coordinates, source_lines,
    )
}

fn truncate_over_budget_lines_with_markers(
    content: &str,
    max_tokens: usize,
    line_markers: bool,
    recovery_coordinates: bool,
    source_lines: Option<NewlineAnchors>,
) -> (String, OmissionCoordinates, Option<DisplayedSourceSpans>) {
    let truncate_middle = |source_lines: Option<NewlineAnchors>| {
        let (text, spans) = truncate_middle_to_token_ceiling(content, max_tokens);
        let gap = (spans[0].1, spans[2].0);
        let omitted = if recovery_coordinates && gap.0 < gap.1 {
            let lines = source_lines.unwrap_or_else(|| NewlineAnchors::new(content));
            let span = lines.omission(content, gap);
            vec![(span.first, span.last)]
        } else {
            Vec::new()
        };
        (
            text,
            OmissionCoordinates { lines: omitted, has_line_markers: false },
            Some(spans),
        )
    };
    const BEFORE_MIDDLE: &str = "\n[omitted before retained middle]\n";
    const AFTER_MIDDLE: &str = "\n[omitted after retained middle]\n";
    let marker_tokens = approx_token_count(BEFORE_MIDDLE) + approx_token_count(AFTER_MIDDLE);
    // Leave room for useful UTF-8 content in each retained region.
    if max_tokens <= marker_tokens + 4 {
        return truncate_middle(source_lines);
    }

    let mut retained_bytes =
        approx_bytes_for_tokens(max_tokens - marker_tokens).min(content.len().saturating_sub(1));
    let mut candidate = String::new();
    let source_lines =
        source_lines.or_else(|| line_markers.then(|| NewlineAnchors::new(content)));
    loop {
        let head = retained_bytes.saturating_mul(2) / 5;
        let middle = retained_bytes / 5;
        let tail = retained_bytes - head - middle;
        let middle_start = (content.len() - middle) / 2;
        candidate.clear();
        let head_text = retained_text(content, 0, content.floor_char_boundary(head));
        let middle_text = retained_text(
            content,
            content.ceil_char_boundary(middle_start),
            content.floor_char_boundary(middle_start + middle),
        );
        let tail_text = retained_text(
            content,
            content.ceil_char_boundary(content.len() - tail),
            content.len(),
        );
        let middle_offset = middle_text.as_ptr() as usize - content.as_ptr() as usize;
        let tail_offset = tail_text.as_ptr() as usize - content.as_ptr() as usize;
        let gaps = [
            (head_text.len(), middle_offset),
            (middle_offset + middle_text.len(), tail_offset),
        ];
        let markers = source_lines.filter(|_| line_markers).map(|lines| {
            let spans = gaps.map(|gap| lines.omission(content, gap));
            let total = lines.line_count(content);
            ([spans[0].marker(total), spans[1].marker(total)], spans)
        });
        let [before, after] = markers.as_ref().map_or([BEFORE_MIDDLE, AFTER_MIDDLE], |(text, _)| {
            [text[0].as_str(), text[1].as_str()]
        });
        let _ = write!(
            candidate,
            "{}{}{}{}{}",
            head_text,
            before,
            middle_text,
            after,
            tail_text
        );
        let actual_tokens = approx_token_count(&candidate);
        if actual_tokens <= max_tokens {
            let spans = [
                (0, head_text.len()),
                (middle_offset, middle_offset + middle_text.len()),
                (tail_offset, tail_offset + tail_text.len()),
            ];
            let omitted = if recovery_coordinates {
                // An empty retained middle merely splits a single gap.
                // Merging touched line ranges coalesces it again.
                let omitted_spans = markers.map(|(_, spans)| spans).unwrap_or_else(|| {
                    let lines = source_lines.unwrap_or_else(|| NewlineAnchors::new(content));
                    gaps.map(|gap| lines.omission(content, gap))
                });
                recover_omitted_lines(gaps, omitted_spans)
            } else {
                Vec::new()
            };
            return (
                candidate,
                OmissionCoordinates { lines: omitted, has_line_markers: line_markers },
                Some(spans),
            );
        }
        // Scale by the observed token density; a token delta is not a byte delta.
        retained_bytes = retained_bytes
            .saturating_mul(max_tokens - marker_tokens)
            .checked_div(actual_tokens - marker_tokens)
            .unwrap_or(0)
            // Guarantee geometric progress even when the sampled density
            // changes across UTF-8 boundaries or retained regions.
            .min(retained_bytes.saturating_sub(retained_bytes.div_ceil(8)));
        if retained_bytes < 3 {
            return truncate_middle(source_lines);
        }
    }
}

// Prefer complete source lines at omission seams. If a sampled region cannot
// fit even one line, retain its UTF-8-safe fragment so a long line remains useful.
fn retained_text(content: &str, start: usize, end: usize) -> &str {
    // A sub-character sample can round its start past its end.
    let start = start.min(end);
    let region = &content[start..end];
    let line_start = if start == 0 || content.as_bytes()[start - 1] == b'\n' {
        0
    } else {
        region.find('\n').map_or(region.len(), |index| index + 1)
    };
    let line_end = if end == content.len() || region.ends_with('\n') {
        region.len()
    } else {
        region.rfind('\n').map_or(0, |index| index + 1)
    };
    if line_start < line_end {
        &region[line_start..line_end]
    } else {
        region
    }
}

fn truncate_middle_to_token_ceiling(content: &str, max_tokens: usize) -> (String, DisplayedSourceSpans) {
    const MARKER: &str = "\n[...]\n";
    let marker = if max_tokens >= approx_token_count(MARKER) + 4 {
        MARKER
    } else if max_tokens > 0 {
        "…"
    } else {
        ""
    };
    let mut bytes =
        approx_bytes_for_tokens(max_tokens - approx_token_count(marker)).min(content.len());
    let marker_tokens = approx_token_count(marker);
    let mut candidate = String::new();
    loop {
        let mut head = if marker.is_empty() {
            bytes
        } else {
            bytes.div_ceil(2)
        };
        if content.floor_char_boundary(head) == 0 {
            head = content.floor_char_boundary(bytes);
        }
        let tail = bytes - head;
        candidate.clear();
        let head_text = retained_text(content, 0, content.floor_char_boundary(head));
        let tail_text = retained_text(
            content,
            content.ceil_char_boundary(content.len() - tail),
            content.len(),
        );
        let _ = write!(candidate, "{head_text}{marker}{tail_text}");
        let tokens = approx_token_count(&candidate);
        if tokens <= max_tokens {
            return (
                candidate,
                [(0, head_text.len()), (0, 0), (content.len() - tail_text.len(), content.len())],
            );
        }
        bytes = bytes
            .saturating_mul(max_tokens - marker_tokens)
            .checked_div(tokens - marker_tokens)
            .unwrap_or(0)
            .min(bytes.saturating_sub(bytes.div_ceil(8)));
    }
}

pub fn formatted_truncate_text_with_output_limit(
    content: &str,
    limits: OutputLimitResolution,
) -> TruncatedTextOutput {
    formatted_truncate_text_to_token_ceiling(content, limits.applied_limit, false, false).0
}

/// The ordinary formatted output and its exact omitted source line ranges,
/// without changing the visible formatting to add line markers.
pub fn formatted_truncate_text_with_recovery(
    content: &str,
    limits: OutputLimitResolution,
) -> (TruncatedTextOutput, Vec<(usize, usize)>) {
    let (output, omitted_lines, _) =
        formatted_truncate_text_to_token_ceiling(content, limits.applied_limit, false, true);
    (output, omitted_lines.lines)
}

/// A formatted truncation whose omission markers name source line ranges.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LineMarkedTruncation {
    /// The supplied text byte ranges, excluding generated notices. Outlined
    /// JSON does not have a verbatim source mapping.
    pub displayed_source_spans: Option<DisplayedSourceSpans>,
    pub output: TruncatedTextOutput,
    /// Ordered, 1-based inclusive source line runs that were cut or outlined.
    /// Lines partially retained at a seam also belong to these ranges.
    pub omitted_lines: Vec<(usize, usize)>,
    /// Whether the display includes generated line-coordinate markers.
    pub has_line_markers: bool,
}

impl LineMarkedTruncation {
    /// The complete first omitted run, even when no marker fits.
    /// The recovery reader bounds delivery and supplies continuation; clipping
    /// the known range here would discard the rest of its recovery scope.
    pub fn first_omitted_line_range(&self) -> Option<(usize, usize)> {
        self.omitted_lines.first().copied()
    }
}

/// Formatted truncation with source-line markers where the budget permits
/// and exact omitted ranges even when no marker fits. A recovery selector
/// needs an artifact with the same line coordinates as `content`.
pub fn formatted_truncate_text_with_line_markers(
    content: &str,
    limits: OutputLimitResolution,
) -> LineMarkedTruncation {
    let (output, omitted_lines, displayed_source_spans) =
        formatted_truncate_text_to_token_ceiling(content, limits.applied_limit, true, true);
    LineMarkedTruncation {
        displayed_source_spans,
        output,
        omitted_lines: omitted_lines.lines,
        has_line_markers: omitted_lines.has_line_markers,
    }
}

fn formatted_truncate_text_to_token_ceiling(
    content: &str,
    max_tokens: usize,
    line_markers: bool,
    recovery_coordinates: bool,
) -> (TruncatedTextOutput, OmissionCoordinates, Option<DisplayedSourceSpans>) {
    if max_tokens == 0 {
        let (text, omitted_lines, spans) = truncate_over_budget_text_with_markers(
            content,
            max_tokens,
            line_markers,
            recovery_coordinates,
            None,
        );
        return (
            TruncatedTextOutput {
                text,
                was_truncated: !content.is_empty(),
            },
            omitted_lines,
            spans,
        );
    }
    let original_tokens = approx_token_count(content);
    if original_tokens <= max_tokens {
        let output = TruncatedTextOutput {
            text: content.to_owned(),
            was_truncated: false,
        };
        return (
            output,
            OmissionCoordinates::default(),
            Some([(0, content.len()), (0, 0), (0, 0)]),
        );
    }
    let source_lines = NewlineAnchors::new(content);
    let warning = format!(
        "Warning: truncated output (estimated original tokens: {original_tokens})\nTotal output lines: {}\n\n",
        source_lines.line_count(content),
    );
    let warning_tokens = approx_token_count(&warning);
    // Keep at least half the budget for source evidence. At small budgets the
    // inline omission marker communicates truncation without consuming the
    // space needed to identify each retained text run.
    let (text, omitted_lines, displayed_source_spans) = if max_tokens > warning_tokens.saturating_mul(2) {
        let (text, omitted_lines, bytes) = truncate_over_budget_text_with_markers(
            content,
            max_tokens - warning_tokens,
            line_markers,
            recovery_coordinates,
            Some(source_lines),
        );
        (format!("{warning}{text}"), omitted_lines, bytes)
    } else {
        truncate_over_budget_text_with_markers(
            content, max_tokens, line_markers, recovery_coordinates, Some(source_lines),
        )
    };
    let output = TruncatedTextOutput {
        text,
        was_truncated: true,
    };
    (output, omitted_lines, displayed_source_spans)
}

/// Recognize validation output for diagnostic budgeting and summarization.
/// This heuristic does not grant execution permission or classify side effects.
pub fn looks_like_validation_command(command: &str) -> bool {
    let command = if command.bytes().any(|byte| byte.is_ascii_uppercase()) {
        Cow::Owned(command.to_ascii_lowercase())
    } else {
        Cow::Borrowed(command)
    };
    let words = command.split_ascii_whitespace().collect::<Vec<_>>();
    validation_invocation(&words)
}

fn validation_invocation(mut words: &[&str]) -> bool {
    loop {
        let Some((program, args)) = words.split_first() else {
            return false;
        };
        let program = program.trim_matches(['\'', '"']);
        let program = program.rsplit(['/', '\\']).next().unwrap_or(program);
        let program = program.strip_suffix(".exe").unwrap_or(program);
        // Only inspect executable positions and known launchers. Mentions in echo,
        // file reads, commit messages, or other arguments are not validation runs.
        match (program, args) {
            ("&" | "npx" | "bunx", args)
            | ("uv" | "poetry" | "pipx", ["run", args @ ..])
            | ("pnpm", ["exec", args @ ..]) => {
                words = args;
                continue;
            }
            _ => {}
        }
        if args
            .iter()
            .take_while(|arg| **arg != "--")
            .any(|arg| matches!(*arg, "--help" | "-h" | "--version"))
        {
            return false;
        }
        return match (program, args) {
            ("cargo", args) => {
                let args = if args.first().is_some_and(|arg| arg.starts_with('+')) {
                    &args[1..]
                } else {
                    args
                };
                matches!(
                    args,
                    ["build" | "check" | "test" | "nextest" | "clippy", ..]
                )
            }
            ("rustc" | "pytest" | "vitest" | "tsc" | "eslint" | "ruff" | "mypy", _) => true,
            ("python" | "python3" | "py", args) => {
                // The repository runner is invoked with Python's isolated and
                // no-bytecode flags. They do not change which script runs.
                let first = args
                    .iter()
                    .position(|arg| !matches!(*arg, "-i" | "-b"))
                    .unwrap_or(args.len());
                match &args[first..] {
                    ["-m", "unittest" | "pytest", ..] => true,
                    [script, ..] => {
                        script.rsplit(['/', '\\']).next() == Some("rust_test_runner.py")
                    }
                    _ => false,
                }
            }
            ("just", args) => just_validation_invocation(args),
            ("npm" | "pnpm" | "yarn", ["test" | "build" | "lint" | "typecheck", ..])
            | ("npm" | "pnpm" | "yarn", ["run", "test" | "build" | "lint" | "typecheck", ..])
            | ("dotnet" | "go", ["test", ..])
            | ("node", ["--test", ..]) => true,
            _ => false,
        };
    }
}

fn just_validation_invocation(mut args: &[&str]) -> bool {
    while let Some((arg, rest)) = args.split_first() {
        match *arg {
            "--" => {
                args = rest;
                break;
            }
            "-f" | "--justfile" | "-d" | "--working-directory" => {
                let Some((value, remaining)) = rest.split_first() else {
                    return false;
                };
                args = remaining;
                // The command display can quote a path containing spaces.
                if let Some(quote @ ('\'' | '"')) = value.chars().next()
                    && !value.ends_with(quote)
                {
                    let Some(end) = args.iter().position(|word| word.ends_with(quote)) else {
                        return false;
                    };
                    args = &args[end + 1..];
                }
            }
            "-q" | "--quiet" | "-v" | "--verbose" | "--no-dotenv" => args = rest,
            "--set" => {
                let [_, _, remaining @ ..] = rest else {
                    return false;
                };
                args = remaining;
            }
            value
                if value.starts_with("--justfile=")
                    || value.starts_with("--working-directory=") =>
            {
                args = rest;
            }
            _ => break,
        }
    }
    matches!(
        args,
        [
            "test"
                | "test-fast"
                | "core-test"
                | "core-test-fast"
                | "core-gate"
                | "core-test-lane"
                | "_core-test-lane-reserved"
                | "core-test-parity"
                | "test-lane"
                | "test-lane-main"
                | "test-lane-fast"
                | "test-lane-package"
                | "validate-crate"
                | "validate-crate-focused"
                | "validate-crate-full"
                | "clippy"
                | "clippy-workspace"
                | "clippy-lane"
                | "fmt-check"
                | "fmt-check-fast"
                | "sdk-ts-check"
                | "sdk-python-check"
                | "config-schema-check"
                | "config-schema-protocol-check"
                | "app-server-schema-check"
                | "check"
                | "fix",
            ..,
        ]
    )
}

fn is_high_signal_diagnostic(command_text: Option<&str>, output_text: &str) -> bool {
    if command_text.is_some_and(looks_like_validation_command) {
        return true;
    }

    let mut lines = output_text.lines().peekable();
    while let Some(line) = lines.next() {
        let line = line.trim_start();
        let failure_list = line.eq_ignore_ascii_case("failures:") && {
            while lines.peek().is_some_and(|next| next.trim().is_empty()) {
                lines.next();
            }
            lines
                .peek()
                .is_some_and(|next| next.len() > next.trim_start().len())
        };
        let compiler_error = line.match_indices(':').any(|(index, _)| {
            let (before, after) = line.split_at(index);
            // Rust paths such as serde::de::Error::custom are source text,
            // not diagnostic labels. Keep location-prefixed single colons.
            if before.ends_with(':') || after.starts_with("::") {
                return false;
            }
            let part = before.rsplit(':').next().unwrap_or_default().trim_start();
            part.eq_ignore_ascii_case("error")
                || part.eq_ignore_ascii_case("warning")
                || ["error ts", "error msb"].iter().any(|prefix| {
                    strip_prefix_ascii_case(part, prefix).is_some_and(|code| {
                        !code.is_empty() && code.bytes().all(|byte| byte.is_ascii_digit())
                    })
                })
        });
        let rust_panic = strip_prefix_ascii_case(line, "thread '").is_some_and(|rest| {
            rest.split_once('\'').is_some_and(|(name, message)| {
                !name.is_empty() && strip_prefix_ascii_case(message, " panicked at").is_some()
            })
        });
        if compiler_error
            || rust_panic
            || line.eq_ignore_ascii_case("FAILED")
            || failure_list
            || line.eq_ignore_ascii_case("caused by:")
            || [
                "stack backtrace:",
                "traceback (most recent call last):",
                "error[e",
                "npm err!",
                "test result: failed",
                "assertionerror",
                "segmentation fault",
            ]
            .iter()
            .any(|prefix| strip_prefix_ascii_case(line, prefix).is_some())
        {
            return true;
        }
    }
    false
}

fn strip_prefix_ascii_case<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    text.get(..prefix.len())
        .filter(|start| start.eq_ignore_ascii_case(prefix))
        .map(|_| &text[prefix.len()..])
}

pub fn formatted_truncate_text(content: &str, policy: TruncationPolicy) -> String {
    if let TruncationPolicy::Tokens(max_tokens) = policy {
        return formatted_truncate_text_to_token_ceiling(content, max_tokens, false, false)
            .0
            .text;
    }
    let budget = policy.byte_budget();
    if content.len() <= budget {
        return content.to_string();
    }
    if budget == 0 {
        return String::new();
    }
    let warning = format!(
        "Warning: truncated output (estimated original tokens: {})\nTotal output lines: {}\n\n",
        approx_token_count(content),
        content.lines().count(),
    );
    if warning.len() <= budget / 2 {
        let body = truncate_to_byte_ceiling(content, budget - warning.len());
        return warning + &body;
    }
    truncate_to_byte_ceiling(content, budget)
}

/// The public byte policy budgets source bytes, excluding its marker. Use a
/// separate helper for packets whose entire serialized text must fit.
fn truncate_to_byte_ceiling(content: &str, budget: usize) -> String {
    if content.len() <= budget {
        return content.to_owned();
    }
    let marker_bytes = format!("…{} chars truncated…", content.len()).len();
    if budget > marker_bytes {
        return truncate_text(content, TruncationPolicy::Bytes(budget - marker_bytes));
    }
    let marker = if budget >= "…".len() { "…" } else { "" };
    let retain = budget - marker.len();
    let head = content.floor_char_boundary(retain.div_ceil(2));
    let tail = content.ceil_char_boundary(content.len() - (retain - head));
    format!("{}{marker}{}", &content[..head], &content[tail..])
}

pub fn truncate_text(content: &str, policy: TruncationPolicy) -> String {
    policy.truncate_text(content)
}


/// Spend the text budget in source order, including any omission notice.
/// A zero budget emits no text. Non-text items keep their relative order.
pub fn truncate_function_output_items_with_policy(
    items: &[FunctionCallOutputContentItem],
    policy: TruncationPolicy,
) -> Vec<FunctionCallOutputContentItem> {
    let mut out = Vec::with_capacity(items.len());
    let (mut remaining, cost) = match policy {
        TruncationPolicy::Bytes(budget) => (budget, str::len as fn(&str) -> usize),
        TruncationPolicy::Tokens(budget) => (budget, approx_token_count as fn(&str) -> usize),
    };
    let mut exhausted = remaining == 0;
    let mut omitted = 0;

    for item in items {
        match item {
            FunctionCallOutputContentItem::InputText { text } => {
                if exhausted {
                    omitted += usize::from(!text.is_empty());
                    continue;
                }
                let text_cost = cost(text);
                if text_cost <= remaining {
                    remaining -= text_cost;
                    out.push(item.clone());
                    exhausted = remaining == 0;
                } else {
                    let snippet = match policy {
                        TruncationPolicy::Bytes(_) => truncate_to_byte_ceiling(text, remaining),
                        TruncationPolicy::Tokens(_) => {
                            truncate_text(text, TruncationPolicy::Tokens(remaining))
                        }
                    };
                    if snippet.is_empty() {
                        omitted += 1;
                    } else {
                        remaining -= cost(&snippet);
                        out.push(FunctionCallOutputContentItem::InputText { text: snippet });
                    }
                    exhausted = true;
                }
            }
            FunctionCallOutputContentItem::InputImage { .. }
            | FunctionCallOutputContentItem::EncryptedContent { .. } => out.push(item.clone()),
        }
    }

    if omitted > 0 {
        let notice = format!("[omitted {omitted} text items ...]");
        if cost(&notice) <= remaining {
            out.push(FunctionCallOutputContentItem::InputText { text: notice });
        }
    }

    out
}

pub fn approx_tokens_from_byte_count_i64(bytes: i64) -> i64 {
    if bytes <= 0 {
        return 0;
    }

    let bytes = usize::try_from(bytes).unwrap_or(usize::MAX);
    i64::try_from(approx_tokens_from_byte_count(bytes)).unwrap_or(i64::MAX)
}

