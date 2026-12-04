//! Trait for converting `Snippet` to `DisplayList`.
use std::{
    cmp::Reverse,
    collections::{BTreeMap, BinaryHeap},
};

use super::*;
use crate::{
    formatter::get_term_style,
    snippet,
    source_view::{char_width, SourceView},
};

/// Borrow each line without its LF or CRLF, retaining the terminator's scalar length.
fn source_lines(source: &str) -> impl Iterator<Item = (&str, usize)> {
    source.split_inclusive('\n').map(|line| {
        if let Some(text) = line.strip_suffix("\r\n") {
            (text, 2)
        } else if let Some(text) = line.strip_suffix('\n') {
            (text, 1)
        } else {
            (line, 0)
        }
    })
}

fn label_lines(label: &str) -> impl Iterator<Item = &str> {
    // Unlike lines(), an empty label still describes one row. Preserve interior
    // blank lines, but don't add a redundant row for a final line ending.
    std::iter::once(label)
        .filter(|label| label.is_empty())
        .chain(label.lines())
}

fn label_fragment(content: &str, style: DisplayTextStyle) -> Vec<DisplayTextFragment<'_>> {
    vec![DisplayTextFragment { content, style }]
}

fn raw_annotation(
    annotation: snippet::Annotation<'_>,
    source_aligned: bool,
    style: DisplayTextStyle,
) -> impl Iterator<Item = DisplayLine<'_>> {
    label_lines(annotation.label.unwrap_or_default())
        .enumerate()
        .map(move |(i, label)| {
            DisplayLine::Raw(DisplayRawLine::Annotation {
                annotation: Annotation {
                    annotation_type: DisplayAnnotationType::from(annotation.annotation_type),
                    id: annotation.id,
                    label: label_fragment(label, style),
                },
                source_aligned,
                continuation: i != 0,
            })
        })
}

fn source_row<'a>(
    lineno: Option<usize>,
    inline_marks: Vec<DisplayMark>,
    line: DisplaySourceLine<'a>,
) -> DisplayLine<'a> {
    DisplayLine::Source {
        lineno,
        inline_marks,
        line,
    }
}

fn fold_body(body: Vec<DisplayLine<'_>>) -> Vec<DisplayLine<'_>> {
    let mut folded = Vec::new();
    let mut pending = Vec::new();
    let mut follows_inline_start = false;

    for row in body {
        let (annotation, inline_start) = match &row {
            DisplayLine::Source {
                line, inline_marks, ..
            } => (
                matches!(line, DisplaySourceLine::Annotation { .. }),
                inline_marks
                    .iter()
                    .any(|mark| mark.mark_type == DisplayMarkType::AnnotationStart),
            ),
            _ => (false, false),
        };
        if !(annotation || inline_start) {
            pending.push(row);
            continue;
        }

        if pending.len() > 2 {
            // The already retained inline start counts toward the leading context.
            let (head, tail) = if pending.len() + usize::from(follows_inline_start) > 8 {
                (4 - usize::from(follows_inline_start), 2)
            } else {
                (0, 1)
            };
            let tail_start = pending.len() - tail;
            let inline_marks = match &pending[head] {
                DisplayLine::Source { inline_marks, .. } => inline_marks.clone(),
                _ => Vec::new(),
            };
            let mut run = pending.drain(..);
            folded.extend(run.by_ref().take(head));
            folded.push(DisplayLine::Fold { inline_marks });
            folded.extend(run.skip(tail_start - head));
        } else {
            folded.append(&mut pending);
        }
        folded.push(row);
        follows_inline_start = inline_start;
    }
    folded
}

#[derive(Default)]
struct Lanes {
    // Number lanes from the right, so shorter mark lists keep the same position
    // when the formatter right-aligns them with the widest row.
    active: BTreeMap<usize, (usize, DisplayMarkType)>,
    free: BinaryHeap<Reverse<usize>>,
    next: usize,
}

impl Lanes {
    fn reserve(&mut self) -> usize {
        self.free
            .pop()
            .map(|Reverse(lane)| lane)
            .unwrap_or_else(|| {
                let lane = self.next;
                self.next += 1;
                lane
            })
    }

    fn finish(&mut self, lane: usize) {
        self.active.remove(&lane);
        self.free.push(Reverse(lane));
    }

    fn marks(&self, annotations: &[snippet::SourceAnnotation<'_>]) -> Vec<DisplayMark> {
        let mut marks = Vec::new();
        if let Some((&last, _)) = self.active.iter().next_back() {
            marks.resize(
                last + 1,
                DisplayMark {
                    mark_type: DisplayMarkType::AnnotationThrough,
                    annotation_type: DisplayAnnotationType::None,
                },
            );
            for (&lane, (id, mark_type)) in &self.active {
                marks[last - lane] = DisplayMark {
                    mark_type: mark_type.clone(),
                    annotation_type: annotations[*id].annotation_type.into(),
                };
            }
        }
        marks
    }

    fn push_inline_starts(&mut self) {
        for (_, mark) in self.active.values_mut() {
            *mark = DisplayMarkType::AnnotationThrough;
        }
    }
}

enum Action {
    Standalone,
    Start {
        lane: usize,
        inline: bool,
        range: (usize, usize),
    },
    End(usize),
}

fn format_slice<'a>(
    slice: snippet::Slice<'a>,
    is_first: bool,
    has_footer: bool,
    margin: Option<Margin>,
    body: &mut Vec<DisplayLine<'a>>,
) {
    let annotations = &slice.annotations;
    let source_len = if annotations.is_empty() {
        0
    } else {
        slice.source.chars().count()
    };
    for annotation in annotations {
        let (start, end) = annotation.range;
        assert!(
            start <= end && end <= source_len,
            "SourceAnnotation range {:?} must satisfy start <= end <= source length {}",
            annotation.range,
            source_len,
        );
    }
    let mut pending: Vec<_> = (0..annotations.len()).collect();
    pending.sort_unstable_by_key(|&id| (annotations[id].range.0, id));
    let mut pending = pending.into_iter().peekable();

    let terminal_point = annotations
        .iter()
        .any(|annotation| annotation.range == (source_len, source_len))
        && (slice.source.ends_with('\n') || slice.source.is_empty());
    let terminal_line = std::iter::once(("", 0)).filter(|_| terminal_point);
    let mut lanes = Lanes::default();
    let mut actions = Vec::new();
    let mut columns = Vec::new();
    let mut rows = Vec::new();
    let mut line_start = 0;
    let mut origin_position = None;

    for (i, (line, terminator_len)) in source_lines(slice.source).chain(terminal_line).enumerate() {
        let lineno = slice
            .line_start
            .checked_add(i)
            .expect("Slice line number exceeds usize");
        let scalar_len = line.chars().count();
        let line_end = line_start + scalar_len;
        let next_start = line_end + terminator_len;
        // Offsets inside a CRLF belong to this line, but its entire terminator
        // occupies one virtual cell after the source text.
        let has_start = |id: usize| {
            let start = annotations[id].range.0;
            start < next_start || (terminator_len == 0 && start == next_start)
        };
        for (&lane, &(id, _)) in &lanes.active {
            if annotations[id].range.1 <= next_start {
                actions.push((id, Action::End(lane)));
            }
        }

        if !actions.is_empty() || pending.peek().copied().map_or(false, has_start) {
            columns.clear();
            columns.push(0);
            for ch in line.chars() {
                let col = *columns.last().unwrap();
                columns.push(col + char_width(ch, col));
            }
            let width = columns[scalar_len];
            let view = SourceView::new(line, width, margin);
            let col = |pos: usize| columns[pos.min(line_end) - line_start];
            let end_col = |pos: usize| col(pos) + usize::from(pos > line_end);
            while let Some(id) = pending.next_if(|&id| has_start(id)) {
                let (start, end) = annotations[id].range;
                if id == 0 {
                    origin_position = Some((lineno, start.min(line_end) - line_start + 1));
                }
                if end <= next_start {
                    actions.push((id, Action::Standalone));
                } else {
                    let lane = lanes.reserve();
                    let start_col = col(start);
                    let range = view.project(start_col, start_col + 1);
                    let inline = start == line_start || range.0 == range.1;
                    if inline {
                        lanes
                            .active
                            .insert(lane, (id, DisplayMarkType::AnnotationStart));
                    }
                    actions.push((
                        id,
                        Action::Start {
                            lane,
                            inline,
                            range,
                        },
                    ));
                }
            }

            rows.push(source_row(
                Some(lineno),
                lanes.marks(annotations),
                DisplaySourceLine::Content {
                    text: line,
                    range: (line_start, line_end),
                },
            ));
            lanes.push_inline_starts();

            // Endpoints were gathered by lane and starts by offset. Rows on
            // this source line still follow the caller's annotation order.
            actions.sort_unstable_by_key(|(id, _)| *id);
            for (id, action) in actions.drain(..) {
                let annotation = &annotations[id];
                let kind = annotation.annotation_type;
                match action {
                    Action::Start {
                        lane,
                        inline,
                        range,
                    } => {
                        if !inline {
                            rows.push(source_row(
                                None,
                                lanes.marks(annotations),
                                DisplaySourceLine::Annotation {
                                    annotation: Annotation {
                                        annotation_type: DisplayAnnotationType::None,
                                        id: None,
                                        label: Vec::new(),
                                    },
                                    range,
                                    annotation_type: kind.into(),
                                    annotation_part: DisplayAnnotationPart::MultilineStart,
                                },
                            ));
                            lanes
                                .active
                                .insert(lane, (id, DisplayMarkType::AnnotationThrough));
                        }
                    }
                    Action::Standalone | Action::End(_) => {
                        let end = end_col(annotation.range.1);
                        let (start, part) = match action {
                            Action::End(_) => {
                                (end.saturating_sub(1), DisplayAnnotationPart::MultilineEnd)
                            }
                            _ => (col(annotation.range.0), DisplayAnnotationPart::Standalone),
                        };
                        let range = view.project(start, end.max(start + 1));
                        for (i, label) in label_lines(annotation.label).enumerate() {
                            rows.push(source_row(
                                None,
                                lanes.marks(annotations),
                                DisplaySourceLine::Annotation {
                                    annotation: Annotation {
                                        annotation_type: match kind {
                                            snippet::AnnotationType::Error
                                            | snippet::AnnotationType::Warning => {
                                                DisplayAnnotationType::None
                                            }
                                            _ => kind.into(),
                                        },
                                        id: None,
                                        label: label_fragment(label, DisplayTextStyle::Regular),
                                    },
                                    range,
                                    annotation_type: kind.into(),
                                    annotation_part: if i == 0 {
                                        part.clone()
                                    } else {
                                        DisplayAnnotationPart::LabelContinuation
                                    },
                                },
                            ));
                            if i == 0 {
                                if let Action::End(lane) = action {
                                    lanes.finish(lane);
                                }
                            }
                        }
                    }
                }
            }
        } else {
            rows.push(source_row(
                Some(lineno),
                lanes.marks(annotations),
                DisplaySourceLine::Content {
                    text: line,
                    range: (line_start, line_end),
                },
            ));
        }
        line_start = next_start;
    }

    debug_assert!(pending.next().is_none() && lanes.active.is_empty());
    if let Some(path) = slice.origin {
        body.push(DisplayLine::Raw(DisplayRawLine::Origin {
            path,
            pos: origin_position,
            header_type: if is_first {
                DisplayHeaderType::Initial
            } else {
                DisplayHeaderType::Continuation
            },
        }));
    }
    let need_empty_header = slice.origin.is_some() || is_first;
    if slice.fold {
        rows = fold_body(rows);
    }
    let need_empty_footer = has_footer || need_empty_header || !rows.is_empty();
    if need_empty_header {
        body.push(source_row(None, Vec::new(), DisplaySourceLine::Empty));
    }
    body.append(&mut rows);
    if need_empty_footer {
        body.push(source_row(None, Vec::new(), DisplaySourceLine::Empty));
    }
}

impl<'a> From<snippet::Snippet<'a>> for DisplayList<'a> {
    fn from(
        snippet::Snippet {
            title,
            footer,
            slices,
            opt,
        }: snippet::Snippet<'a>,
    ) -> DisplayList<'a> {
        let mut body = Vec::new();
        if let Some(annotation) = title {
            body.extend(raw_annotation(
                annotation,
                false,
                DisplayTextStyle::Emphasis,
            ));
        }
        for (idx, slice) in slices.into_iter().enumerate() {
            format_slice(slice, idx == 0, !footer.is_empty(), opt.margin, &mut body);
        }
        for annotation in footer {
            body.extend(raw_annotation(annotation, true, DisplayTextStyle::Regular));
        }
        Self {
            body,
            stylesheet: get_term_style(opt.color),
            anonymized_line_numbers: opt.anonymized_line_numbers,
            margin: opt.margin,
        }
    }
}

impl From<snippet::AnnotationType> for DisplayAnnotationType {
    fn from(at: snippet::AnnotationType) -> Self {
        match at {
            snippet::AnnotationType::Error => DisplayAnnotationType::Error,
            snippet::AnnotationType::Warning => DisplayAnnotationType::Warning,
            snippet::AnnotationType::Info => DisplayAnnotationType::Info,
            snippet::AnnotationType::Note => DisplayAnnotationType::Note,
            snippet::AnnotationType::Help => DisplayAnnotationType::Help,
        }
    }
}
