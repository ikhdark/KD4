//! Optional, untrusted context for two complete source snapshots. The caller
//! owns authorization, identity and the final (escaped) delivery budget.
mod credentials;
mod eligible_path;

use serde::Serialize;
use std::ops::Range;
pub use eligible_path::eligible_build_input;
pub use eligible_path::can_run;
pub use eligible_path::eligible_code;
pub use eligible_path::eligible_source;
use credentials::labels_secret;
use credentials::sensitive;

// A turn tracks 32 sources. Even if all qualify, their retained payloads
// together fit in one ordinary 8 MiB source snapshot.
pub const MAX_SOURCE_BYTES: usize = 256 * 1024;
const MAX_LINES: usize = 20_000;
const MAX_SPANS: usize = 4;
const MAX_TEXT_BYTES: usize = 1_280;

/// LF-inclusive lines keep CRLF and final-newline changes distinct. The diff
/// engine must operate on these same slices, not a normalized representation.
pub struct Revisions<'a> {
    pub previous: Vec<&'a str>,
    pub observed: Vec<&'a str>,
}

fn lines(bytes: &[u8]) -> Option<Vec<&str>> {
    if bytes.len() > MAX_SOURCE_BYTES {
        return None;
    }
    let text = std::str::from_utf8(bytes).ok()?;
    if text.chars().any(|c| {
        (c.is_control() && !matches!(c, '\n' | '\r' | '\t'))
            || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
    }) {
        return None;
    }
    let lines = text
        .split_inclusive('\n')
        .take(MAX_LINES + 1)
        .collect::<Vec<_>>();
    (lines.len() <= MAX_LINES).then_some(lines)
}

#[derive(Serialize)]
pub struct Excerpt {
    spans: Vec<Span>,
    omitted_spans: usize,
}

#[derive(Serialize)]
struct Span {
    previous: Side,
    observed: Side,
}

#[derive(Serialize)]
struct Side {
    start_line: usize,
    text: String,
    omitted_lines: usize,
}

// A side with no lines is the insertion/deletion boundary, not missing data.
// Never invent an ellipsis inside a line, or sample unmodified neighbors.
fn side(start: usize, lines: &[&str], mut budget: usize) -> Option<Side> {
    let mut text = String::new();
    let mut shown = 0;
    for line in lines {
        if line.len() > budget {
            break;
        }
        if sensitive(line) || labels_secret(line) {
            return None;
        }
        text.push_str(line);
        budget -= line.len();
        shown += 1;
    }
    Some(Side {
        start_line: start + 1,
        text,
        omitted_lines: lines.len() - shown,
    })
}

impl<'a> Revisions<'a> {
    pub fn new(previous: &'a [u8], observed: &'a [u8]) -> Option<Self> {
        Some(Self {
            previous: lines(previous)?,
            observed: lines(observed)?,
        })
    }

    /// Zero-based, half-open changed ranges only. Keep their one-based source
    /// coordinates and count omissions separately from the literal text.
    pub fn excerpt(
        &self,
        edits: impl Iterator<Item = (Range<usize>, Range<usize>)>,
    ) -> Option<Excerpt> {
        let mut result = Excerpt {
            spans: Vec::new(),
            omitted_spans: 0,
        };
        let mut remaining = MAX_TEXT_BYTES;
        for (old, new) in edits {
            let before = self.previous.get(old.clone())?;
            let after = self.observed.get(new.clone())?;
            if before == after {
                continue;
            }
            result.omitted_spans += 1;
            // A credential label can be on the preceding, unchanged line.
            if remaining == 0
                || result.spans.len() == MAX_SPANS
                || self.previous[..old.start]
                    .last()
                    .is_some_and(|line| labels_secret(line))
                || self.observed[..new.start]
                    .last()
                    .is_some_and(|line| labels_secret(line))
            {
                continue;
            }
            let share = if after.is_empty() {
                remaining
            } else {
                remaining / 2
            };
            let Some(previous) = side(old.start, before, share) else {
                continue;
            };
            let Some(observed) = side(new.start, after, remaining - previous.text.len()) else {
                continue;
            };
            let used = previous.text.len() + observed.text.len();
            if used > 0 {
                remaining -= used;
                result.omitted_spans -= 1;
                result.spans.push(Span { previous, observed });
            }
        }
        (!result.spans.is_empty()).then_some(result)
    }
}
