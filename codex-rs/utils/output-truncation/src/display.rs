//! Fit the visible excerpt, markers and recovery coordinates against one token budget.
//! Displayed spans refer to verbatim input bytes, never to generated warning text.

mod json_outline;

use std::fmt::Write;

use super::OutputLimitResolution;
use super::TruncatedTextOutput;
use super::approx_bytes_for_tokens;
use super::approx_token_count;
use super::approx_token_count_exceeds;
use json_outline::outline_oversized_json_lines;

pub(super) fn truncate_over_budget_text(content: &str, max_tokens: usize) -> String {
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
            .unwrap_or((0, 0));
        if seam >= anchor {
            count + count_newlines(&bytes[anchor..seam])
        } else {
            count - count_newlines(&bytes[seam..anchor])
        }
    }

    fn omission(self, content: &str, (start, end): (usize, usize)) -> OmittedLineSpan {
        OmittedLineSpan::from_counts(
            content,
            (start, end),
            self.count_before(content, start),
            self.count_before(content, end),
            0,
        )
    }
}

pub(super) fn count_newlines(input: impl AsRef<[u8]>) -> usize {
    input.as_ref().iter().filter(|&&byte| byte == b'\n').count()
}

/// 1-based inclusive lines touched by an omitted byte range.
pub(super) struct OmittedLineSpan {
    pub(super) first: usize,
    pub(super) last: usize,
    partial: bool,
}

impl OmittedLineSpan {
    // Both truncators know the newline counts at the cut. Keep their distinct
    // incremental counting strategies, but use one rule for line coordinates.
    pub(super) fn from_counts(
        content: &str,
        (start, end): (usize, usize),
        before_start: usize,
        before_end: usize,
        line_offset: usize,
    ) -> Self {
        let bytes = content.as_bytes();
        let follows_newline = |seam: usize| seam > 0 && bytes[seam - 1] == b'\n';
        Self {
            first: before_start + 1 + line_offset,
            last: before_end + 1 + line_offset - usize::from(follows_newline(end)),
            partial: (start > 0 && !follows_newline(start))
                || (end < bytes.len() && end > 0 && !follows_newline(end)),
        }
    }

    pub(super) fn marker(&self, total: usize, artifact_id: Option<&str>) -> String {
        let Self { first, last, partial } = self;
        let (separator, id) = artifact_id.map_or(("", ""), |id| ("; artifact_id=", id));
        format!(
            "\n{OMITTED_LINES_START}{first}-{last} of {total}{}{separator}{id}]\n",
            if *partial { "; boundary lines partially retained" } else { "" },
        )
    }
}

const OMITTED_RANGE_MAX_LINES: usize = 200;
/// Starts the marker that stands for lines left out of a display.
pub const OMITTED_LINES_START: &str = "[omitted lines ";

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

/// Ordered, non-overlapping byte spans copied verbatim from the truncator input.
/// Empty spans pad the fixed-size array (at most head, middle, and tail).
pub type DisplayedSourceSpans = [(usize, usize); 3];

#[derive(Default)]
pub(super) struct OmissionCoordinates {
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
        let (head_text, tail_text) = retained_ends(content, head, tail);
        let middle_text = retained_text(
            content,
            content.ceil_char_boundary(middle_start),
            content.floor_char_boundary(middle_start + middle),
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
            ([spans[0].marker(total, None), spans[1].marker(total, None)], spans)
        });
        let [before, after] = markers.as_ref().map_or([BEFORE_MIDDLE, AFTER_MIDDLE], |(text, _)| {
            [text[0].as_str(), text[1].as_str()]
        });
        let _ = write!(candidate, "{head_text}{before}{middle_text}{after}{tail_text}");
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
        retained_bytes = shrink_retained_bytes(retained_bytes, max_tokens, marker_tokens, actual_tokens);
        if retained_bytes < 3 {
            return truncate_middle(source_lines);
        }
    }
}

// Scale by the observed token density; a token delta is not a byte delta.
// Guarantee geometric progress even when the sampled density changes
// across UTF-8 boundaries or retained regions.
fn shrink_retained_bytes(bytes: usize, max_tokens: usize, marker_tokens: usize, actual_tokens: usize) -> usize {
    bytes
        .saturating_mul(max_tokens - marker_tokens)
        .checked_div(actual_tokens - marker_tokens)
        .unwrap_or(0)
        .min(bytes.saturating_sub(bytes.div_ceil(8)))
}

fn retained_ends(content: &str, head: usize, tail: usize) -> (&str, &str) {
    let head_text = retained_text(content, 0, content.floor_char_boundary(head));
    let tail_start = content.ceil_char_boundary(content.len() - tail);
    (head_text, retained_text(content, tail_start, content.len()))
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
    let marker_tokens = approx_token_count(marker);
    let mut bytes = approx_bytes_for_tokens(max_tokens - marker_tokens).min(content.len());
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
        let (head_text, tail_text) = retained_ends(content, head, tail);
        let _ = write!(candidate, "{head_text}{marker}{tail_text}");
        let tokens = approx_token_count(&candidate);
        if tokens <= max_tokens {
            return (
                candidate,
                [(0, head_text.len()), (0, 0), (content.len() - tail_text.len(), content.len())],
            );
        }
        bytes = shrink_retained_bytes(bytes, max_tokens, marker_tokens, tokens);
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

pub(super) fn formatted_truncate_text_to_token_ceiling(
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
    let warning = super::truncation_warning(original_tokens, source_lines.line_count(content));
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
