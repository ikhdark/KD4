//! Bounded projection of ripgrep JSON lines for guarded search cursors.

use serde::Deserialize;
use serde_json::value::RawValue;

use super::MAX_STREAM_BYTES;

// Keep the native begin/end, binary, unsupported and summary records. For
// text matches the group supplies the path, and the exact line, including
// its terminator, supplies duplicate-literal classification and hydration.
// Only long previews need the first submatch. Never run the regex again.
#[derive(Deserialize)]
struct Event<'a> {
    #[serde(rename = "type")]
    kind: &'a str,
    #[serde(borrow)]
    data: Data<'a>,
}

#[derive(Deserialize)]
struct Data<'a> {
    #[serde(borrow)]
    path: Option<&'a RawValue>,
    line_number: Option<u64>,
    absolute_offset: Option<u64>,
    #[serde(borrow)]
    lines: Option<Line<'a>>,
    #[serde(borrow)]
    submatches: Option<Vec<&'a RawValue>>,
}

#[derive(Deserialize)]
struct Line<'a> {
    #[serde(borrow)]
    text: Option<&'a RawValue>,
}

/// Shorter lines stay whole. The consumer shows 240 UTF-16 units at most, from 80 before the
/// first submatch, so a window has to hold a little more than that on both sides.
const WHOLE_LINE_CHARS: usize = 1024;
const CHARS_BEFORE: usize = 96;
const CHARS_AFTER: usize = 256;

#[derive(Deserialize)]
struct Submatch {
    start: usize,
    end: usize,
}

/// The first submatch as ripgrep reports it, but without the text of a long one.
#[derive(serde::Serialize)]
struct Preview<'a> {
    start: usize,
    end: usize,
    #[serde(rename = "match", skip_serializing_if = "Option::is_none")]
    matched: Option<Matched<'a>>,
}

#[derive(serde::Serialize)]
struct Matched<'a> {
    text: &'a str,
}

pub(super) struct Projection {
    pending: Vec<u8>,
    path: Option<String>,
    previews: bool,
}

/// The part of a long line that a preview can show, and where it is.
fn preview_row(line: u64, start: u64, text: &str, count: usize, first: Option<&RawValue>) -> Option<Vec<u8>> {
    // Two bytes of JSON at least stand for no more than one char.
    if text.len() <= WHOLE_LINE_CHARS {
        return None;
    }
    let text = serde_json::from_str::<String>(text).ok()?;
    let text = text.strip_suffix('\n').map_or(text.as_str(), |text| text.strip_suffix('\r').unwrap_or(text));
    if text.char_indices().nth(WHOLE_LINE_CHARS).is_none() {
        return None;
    }
    let first = first.map(|first| serde_json::from_str::<Submatch>(first.get())).transpose().ok()?;
    let at = first.as_ref().map_or(0, |first| first.start);
    // A match can start at the terminator, which the text no longer has.
    let (before, after) = text.split_at_checked(at.min(text.len()))?;
    let from = before.char_indices().rev().nth(CHARS_BEFORE - 1).map_or(0, |(index, _)| index);
    let to = after.char_indices().nth(CHARS_AFTER).map_or(text.len(), |(index, _)| before.len() + index);
    let first = first.map(|Submatch { start, end }| Preview {
        start,
        end,
        matched: (end <= to).then(|| text.get(start..end)).flatten().map(|text| Matched { text }),
    });
    serde_json::to_vec(&(line, start, &text[from..to], count, first, (from, text.len()))).ok()
}

impl Projection {
    pub(super) fn new(previews: bool) -> Self {
        Self { pending: Vec::new(), path: None, previews }
    }

    // Do not concatenate packets into an unbounded rg capture. Both a
    // single unfinished record and the retained projection have hard caps.
    pub(super) fn push(&mut self, packet: &[u8], output: &mut Vec<u8>) -> bool {
        for chunk in packet.split_inclusive(|&byte| byte == b'\n') {
            if !append(&mut self.pending, chunk) {
                return false;
            }
            if chunk.ends_with(b"\n") {
                if !self.project(output) {
                    return false;
                }
                self.pending.clear();
            }
        }
        true
    }

    // Preserve a malformed final record verbatim. The consumer checks the
    // newline, group framing, summary, traversal statistics and exit status.
    pub(super) fn finish(&self, output: &mut Vec<u8>) -> bool {
        append(output, &self.pending)
    }

    fn project(&mut self, output: &mut Vec<u8>) -> bool {
        let Ok(event) = serde_json::from_slice::<Event<'_>>(&self.pending) else {
            return append(output, &self.pending);
        };
        let data = event.data;
        let path = data.path.map(RawValue::get);
        match event.kind {
            "begin" => self.path = path.map(str::to_owned),
            "end" => self.path = None,
            "match" if path.is_some() && path == self.path.as_deref() => {
                if let (Some(line), Some(start), Some(text), Some(matches)) = (
                    data.line_number,
                    data.absolute_offset,
                    data.lines.and_then(|line| line.text),
                    data.submatches,
                ) {
                    if self.previews
                        && let Some(bytes) = preview_row(line, start, text.get(), matches.len(), matches.first().copied())
                    {
                        return append(output, &bytes) && append(output, b"\n");
                    }
                    // A JSON string has at least two quotes besides its text.
                    let first = if text.get().len() > 242 { matches.first() } else { None };
                    let row = (line, start, text, matches.len(), first);
                    if let Ok(bytes) = serde_json::to_vec(&row) {
                        return append(output, &bytes) && append(output, b"\n");
                    }
                }
            }
            _ => {}
        }
        append(output, &self.pending)
    }
}

pub(super) fn append(target: &mut Vec<u8>, packet: &[u8]) -> bool {
    let size = packet.len().min(MAX_STREAM_BYTES - target.len());
    target.extend_from_slice(&packet[..size]);
    size == packet.len()
}
